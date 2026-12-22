//! Production automatic Hub macOS release signing reconciliation for Agent Station and Darwin
//! Technician.
//!
//! Invoked strictly from existing enabled, adopted, unpaused Gateway release automation when no
//! Gateway self-update or fleet rollout is active. Uses existing `operations`,
//! `operation_idempotency_keys`, and `activities` tables with zero redundant state files and zero
//! new public endpoints:
//!
//! - Replay key is strictly `(target, source_commit)` (`auto:<target>:<commit>`): rebuilding the
//!   same commit with identical unsigned bytes replays verified retained output without
//!   re-dispatching to `mini`; changed unsigned bytes for the same `(target, source_commit)` are
//!   refused with `operation.idempotency_conflict` and never overwrite prior retained outputs.
//! - Precise CI provenance (`run_id`, `run_attempt`, job IDs, immutable artifact ID + digest, and
//!   bound inner input digest) is recorded outside the replay key in `activities`.
//! - Private retention storage lives adjacent to `ORBIT_DB` (`<db_dir>/macos-signing-retained`),
//!   with every ancestor directory verified against symlinks, foreign ownership, and unsafe write
//!   bits before staging or retention.
//! - Existing `mini` fleet readiness (online, idle, and running the target Technician version) is
//!   verified before dispatching so a one-use signing key is never spent against an older
//!   Technician binary on first wake.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs::{self, DirBuilder, File, Permissions};
use std::io::Read as _;
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, PermissionsExt as _};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use data_encoding::HEXLOWER;
use orbit_gateway_core::api::constant_time_eq;
use orbit_gateway_core::db::{
    self, Operation, Status,
    activities::{self, NewActivity},
    idempotency as idb, tools,
};
use orbit_gateway_core::locks::{Key, ResourceKind};
use orbit_gateway_core::macos_signing::{
    ANNOTATOR_REPOSITORY, APPROVED_REPOSITORY, ApprovedArtifact, ApprovedRelease, BinaryTarget,
    OPERATOR_REPOSITORY, ReleaseTarget, RetainedOutcome, RetainedSignedArtifact,
    SignArtifactRequest, SignError, SignedCefRuntimeBinding, SigningTimeouts, VAULT_REPOSITORY,
    error_code, hub_caller, lookup_retained_darwin_technician,
    sign_artifact_retained_with_timeouts,
};
use orbit_proto::action;
use orbit_proto::macos_signing::{
    ANNOTATOR_NATIVE_BUNDLE_PATH, ApprovedBundle, ApprovedHelper, BundleIdentity, HelperIdentity,
    MAX_ARCHIVE_BYTES, MAX_ARCHIVE_ENTRIES, MAX_BINARY_EXTRACTED_BYTES,
    OPERATOR_NATIVE_BUNDLE_PATH, OPERATOR_STT_BUNDLE_PATH, ORBIT_CEF_ARCHIVE_BYTES_PLIST_KEY,
    ORBIT_CEF_ARCHIVE_SHA256_PLIST_KEY, ORBIT_CEF_VERSION_PLIST_KEY, RemoteControlLaunchAgent,
    SIGNING_HOST, Sha256Hex, VAULT_ALLOWED_INFO_PLIST_KEYS, VAULT_APP_GROUP,
    VAULT_CONNECTED_APPS_LAUNCH_AGENT_PATH, VAULT_LAUNCH_AGENT_MAX_BYTES,
    VAULT_MAC_AUTOFILL_BUNDLE_PATH, VAULT_SAFARI_ALLOWED_JS_FILES, VAULT_SAFARI_MAC_BUNDLE_PATH,
    VAULT_SHARED_KEYCHAIN_GROUP, is_valid_release_version, is_valid_source_commit,
    validate_vault_appex_info_plist, validate_vault_launch_agent_plist,
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};
use tokio::time::Instant;
use uuid::Uuid;

use super::APPROVED_STATION_PROOF;
use super::chromium::{self as chromium_auto, PublishedCefRuntime};
use crate::AppState;
use crate::github::release::{
    ArtifactDownloadError, DownloadedArtifactZip, ProductDiscovery, SigningInspection,
    SigningProduct, SigningSettledWatermarks, SigningVerificationError, SigningWatermark,
    VerifiedCiSigningInput,
};

/// Audit command recorded in `activities` for every automatic macOS signing reconciliation outcome.
pub(crate) const AUDIT_COMMAND: &str = "gateway:auto-signing:reconcile";

/// Audit command recorded in `activities` for durable macOS fixed-path migration outcomes.
pub(crate) const MACOS_FIXED_PATH_AUDIT_COMMAND: &str = "gateway:auto-release:macos-fixed-path";

/// Approved live `mini` Technician baseline commit (`13e0444d`) permitted solely for the initial
/// transition to signed fixed-path Darwin Technician builds. Never re-admitted after `mini` has
/// migrated to a confirmed signed Technician worker.
pub(crate) const TRUSTED_BASELINE_SIGNER_COMMIT: &str = "13e0444dba5c539042b74e2bc3b59aec7cc6a32f";

/// Confirmed observed running executable SHA-256 of the approved `13e0444d` baseline on both Macs.
pub(crate) const TRUSTED_BASELINE_SIGNER_BINARY_SHA256: &str =
    "58fa490ccb10ff8c426032d1fd98273a7aac1de31e39dd476c32e44f2a33c70c";

/// Confirmed tarball SHA-256 of the approved `13e0444d` baseline bound by both Macs' successful
/// `tool.update` receipts.
pub(crate) const TRUSTED_BASELINE_SIGNER_TARBALL_SHA256: &str =
    "e34410eba60c3c00946c6c1fe27fd66b6f9bf2e0e784e6b270604b0592f7822e";

/// Exact stable Mac fixed-path Technician implementation commit required (or a proven
/// descendant on protected `refs/heads/main`) before any unmigrated Mac performs its initial
/// signed install.
pub(crate) const DARWIN_FIXED_PATH_CAPABLE_COMMIT: &str =
    "4397f0a3e78f52a436503c33f524f08c46c7cae3";

/// Exact PR A1 merge commit on protected `refs/heads/main` that added `Orbit Agent.app` `.zip`
/// bundle unpack/verify/install support in `agent_install`. Delivering a `.zip` Darwin Technician
/// bundle to any macOS node is strictly gated on proving that the target Mac's currently running
/// `orbit-agent` equals this commit or is a proven descendant on protected `refs/heads/main`.
pub(crate) const DARWIN_APP_BUNDLE_CAPABLE_COMMIT: &str =
    "858c68838f4bf2175925e2e641bcad634fed10cd";

/// Audit path recorded alongside [`AUDIT_COMMAND`].
const AUDIT_PATH: &str = "/api/v1/gateway/release-automation";

/// Leaf directory name for retained signed outputs adjacent to `ORBIT_DB`.
const RETAINED_DIR_NAME: &str = "macos-signing-retained";

/// Leaf directory name for temporary private outer ZIP downloads adjacent to `ORBIT_DB`.
const STAGING_DIR_NAME: &str = "macos-signing-staging";

/// Maximum Station unsigned manifest JSON size inside the verified artifact ZIP (2 MiB).
const MAX_STATION_MANIFEST_BYTES: u64 = 2 * 1024 * 1024;

/// Maximum `Commander.app/Contents/Info.plist` size inside a verified Commander ZIP (256 KiB).
const MAX_COMMANDER_INFO_PLIST_BYTES: u64 = 256 * 1024;

/// Optional outer `Commander.app/Contents/MacOS/` executable for the lazily started panel service
/// daemon. Accepted in both the flat and nested layouts, never inside the nested CEF host.
const COMMANDER_PANEL_SERVICE_ENTRY: &str = "conn-panel-service";

/// Maximum nested `Commander CEF Host.app/Contents/Info.plist` size (64 KiB).
const MAX_COMMANDER_CEF_HOST_INFO_PLIST_BYTES: u64 = 64 * 1024;

/// Local ZIP file header magic (`PK\x03\x04`).
const ZIP_LOCAL_HEADER_MAGIC: [u8; 4] = *b"PK\x03\x04";

/// Expected Station manifest schema version matching `conn/apps/server/tools/release/release-lib.mjs`.
const STATION_MANIFEST_SCHEMA: u32 = 1;

const MINI_SIGNING_PRODUCTS: [SigningProduct; 8] = [
    SigningProduct::AgentStation,
    SigningProduct::DarwinTechnician,
    SigningProduct::Commander,
    SigningProduct::OrbitApp,
    SigningProduct::RemoteControl,
    SigningProduct::Annotator,
    SigningProduct::Operator,
    SigningProduct::Vault,
];

/// Maximum byte length allowed for an Operator helper relative symlink target inside an unsigned
/// ZIP archive (`../Resources/<name>`).
const MAX_OPERATOR_SYMLINK_TARGET_BYTES: u64 = 256;

/// Maximum byte length accepted for an outer `.sha256` sidecar file inside a verified signing
/// artifact ZIP (for example `annotator-<semver>-macos-arm64-unsigned.zip.sha256`).
const MAX_SIDECAR_SHA256_BYTES: u64 = 512;

/// Distinct external signing repositories (outside [`APPROVED_REPOSITORY`]) in
/// [`MINI_SIGNING_PRODUCTS`], paired with their products in deterministic order so each external
/// repository is inspected independently without blocking `hardimpactdev/orbit`.
#[must_use]
pub(crate) fn external_signing_groups() -> Vec<(&'static str, Vec<SigningProduct>)> {
    let mut groups: Vec<(&'static str, Vec<SigningProduct>)> = Vec::new();
    for product in MINI_SIGNING_PRODUCTS {
        let repo = product.repository();
        if repo.eq_ignore_ascii_case(APPROVED_REPOSITORY) {
            continue;
        }
        if let Some((_, products)) = groups
            .iter_mut()
            .find(|(existing, _)| existing.eq_ignore_ascii_case(repo))
        {
            products.push(product);
        } else {
            groups.push((repo, vec![product]));
        }
    }
    groups
}

/// Expected Station manifest kind matching `conn/apps/server/tools/release/release-lib.mjs`.
const STATION_MANIFEST_KIND: &str = "conn-server-macos-arm64-unsigned";

/// Default maximum number of automatic recovery retries after deterministic pre-signing host
/// refusals (`macos_signing.session_unavailable` or `macos_signing.identity_unavailable`).
///
/// With the default capped backoff (`5m`, `15m`, `30m`, then `60m` steady state), 48 recovery
/// retries cover ~46 hours of an unattended logged-out console or locked keychain without spinning
/// or silently abandoning signing.
pub(crate) const DEFAULT_MAX_RECOVERY_ATTEMPTS: u32 = 48;

/// Bounded environmental recovery policy for deterministic pre-signing host refusals on `mini`.
///
/// Strictly limited to `macos_signing.session_unavailable` (no active GUI login for
/// `primary_user`) and `macos_signing.identity_unavailable` (locked keychain / missing Developer
/// ID Application identity), both of which are emitted by `orbit-agent` strictly BEFORE `codesign`
/// runs. Any other failure (including `operation.timed_out`, `sign_failed`, `verify_failed`,
/// `cancelled`, or `interrupted`) remains strictly terminal and never allocates a recovery slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RecoveryPolicy {
    pub max_recovery_attempts: u32,
    pub schedule: &'static [Duration],
    pub cap: Duration,
}

const DEFAULT_RECOVERY_SCHEDULE: &[Duration] = &[
    Duration::from_secs(5 * 60),
    Duration::from_secs(15 * 60),
    Duration::from_secs(30 * 60),
    Duration::from_secs(60 * 60),
];

impl Default for RecoveryPolicy {
    fn default() -> Self {
        Self {
            max_recovery_attempts: DEFAULT_MAX_RECOVERY_ATTEMPTS,
            schedule: DEFAULT_RECOVERY_SCHEDULE,
            cap: Duration::from_secs(60 * 60),
        }
    }
}

impl RecoveryPolicy {
    /// Returns the cooldown duration before recovery attempt `retry_number` (`1`-indexed).
    #[must_use]
    pub(crate) fn delay_for_retry(self, retry_number: u32) -> Duration {
        let index = retry_number.saturating_sub(1) as usize;
        self.schedule.get(index).copied().unwrap_or(self.cap)
    }
}

/// Durable one-use primary replay key strictly bound to `(product, source_commit)`.
///
/// Rebuilt identical bytes for the same `(product, source_commit)` replay the verified retained
/// artifact; changed bytes for the same `(product, source_commit)` fail closed with
/// `operation.idempotency_conflict` and never dispatch a second signing order to `mini`.
#[must_use]
pub(crate) fn idempotency_key(product: SigningProduct, source_commit: &str) -> String {
    format!("auto:{}:{source_commit}", product.id())
}

/// Returns the durable idempotency key for slot `attempt`:
/// - `attempt == 0`: primary key `auto:<product>:<commit>`
/// - `attempt >= 1`: bounded environmental recovery slot `auto:<product>:<commit>:r<attempt>`
#[must_use]
pub(crate) fn slot_idempotency_key(
    product: SigningProduct,
    source_commit: &str,
    attempt: u32,
) -> String {
    if attempt == 0 {
        idempotency_key(product, source_commit)
    } else {
        format!("auto:{}:{source_commit}:r{attempt}", product.id())
    }
}

/// True ONLY for deterministic pre-signing host refusals proving `codesign` never ran.
#[must_use]
pub(crate) fn is_recoverable_environment_error(code: Option<&str>) -> bool {
    matches!(
        code,
        Some(error_code::SESSION_UNAVAILABLE | error_code::IDENTITY_UNAVAILABLE)
    )
}

/// True ONLY for transient transport, storage, or timeout errors that can occur strictly BEFORE a
/// keyed signing `Operation` is admitted into `operation_idempotency_keys` (such as NATS object
/// upload failure, out-bucket preparation failure, or pre-admission transfer timeout).
///
/// Callers MUST verify `idb::find(caller_scope, action::MACOS_APP_SIGN, key).is_none()` before
/// retrying so post-admission or ambiguous failures NEVER re-dispatch.
#[must_use]
pub(crate) fn is_retryable_pre_admission_error(err: &SignError) -> bool {
    matches!(
        err,
        SignError::TransferFailed {
            code: error_code::INPUT_UNAVAILABLE
                | error_code::OUTPUT_UNAVAILABLE
                | error_code::OUTPUT_FAILED,
            ..
        } | SignError::TimedOut(_)
    )
}

#[must_use]
fn is_retryable_pre_admission_code(code: Option<&str>) -> bool {
    matches!(
        code,
        Some(
            error_code::INPUT_UNAVAILABLE
                | error_code::OUTPUT_UNAVAILABLE
                | error_code::OUTPUT_FAILED
                | "operation.timed_out"
        )
    )
}

// Promoted releases (7B-3): signing never waits for a promotion. It signs CI's verified signing inputs as
// they arrive, while a release candidate binds those unsigned inputs (never the signed output), so
// promotion never waits for signing either and the two cannot form a cycle. What signing takes from
// the promoted set is the Technician release the fleet rollout selects (`target_agent_sha`), which
// `automation::promoted` resolves from the active promotion instead of the newest green build.

/// Queries SQLite `activities` + `operations` for each product's newest settled `(source_commit,
/// run_id, run_attempt)` watermark so `inspect_signing_inputs_since` stops scanning settled
/// history on every wake while still inspecting strictly newer runs/attempts on the watermark
/// commit itself.
pub(crate) async fn settled_watermarks(gateway: &AppState) -> db::Result<SigningSettledWatermarks> {
    let caller_scope = hub_caller(gateway)
        .await
        .ok()
        .map(|caller| caller.idempotency_scope);
    let commander_ios = crate::gateway_release::polar::settled_watermark_for(
        orbit_proto::polar_release::ApprovedPolarApp::Commander,
    )
    .await?;
    let operator_ios = crate::gateway_release::polar::settled_watermark_for(
        orbit_proto::polar_release::ApprovedPolarApp::Operator,
    )
    .await?;
    let vault_ios = crate::gateway_release::polar::settled_watermark_for(
        orbit_proto::polar_release::ApprovedPolarApp::Vault,
    )
    .await?;
    Ok(SigningSettledWatermarks {
        agent_station: latest_settled_watermark(
            caller_scope.as_deref(),
            SigningProduct::AgentStation,
        )
        .await?,
        darwin_technician: latest_settled_watermark(
            caller_scope.as_deref(),
            SigningProduct::DarwinTechnician,
        )
        .await?,
        commander: latest_settled_watermark(caller_scope.as_deref(), SigningProduct::Commander)
            .await?,
        orbit_app: latest_settled_watermark(caller_scope.as_deref(), SigningProduct::OrbitApp)
            .await?,
        remote_control: latest_settled_watermark(
            caller_scope.as_deref(),
            SigningProduct::RemoteControl,
        )
        .await?,
        commander_ios,
        annotator: latest_settled_watermark(caller_scope.as_deref(), SigningProduct::Annotator)
            .await?,
        operator: latest_settled_watermark(caller_scope.as_deref(), SigningProduct::Operator)
            .await?,
        operator_ios,
        vault: latest_settled_watermark(caller_scope.as_deref(), SigningProduct::Vault).await?,
        vault_ios,
    })
}

async fn latest_settled_watermark(
    caller_scope: Option<&str>,
    product: SigningProduct,
) -> db::Result<Option<SigningWatermark>> {
    let rows = db::sql(
        "SELECT json_extract(properties, '$.source_commit'),
                json_extract(properties, '$.run_id'),
                json_extract(properties, '$.run_attempt'),
                json_extract(properties, '$.outcome'),
                json_extract(properties, '$.idempotency_key'),
                operation_id,
                error_code,
                coalesce(json_extract(properties, '$.recovery_exhausted'), 0)
         FROM activities
         WHERE command = ?1
           AND target_type = 'macos_signing'
           AND json_extract(properties, '$.product') = ?2
           AND json_extract(properties, '$.outcome') IN ('signed', 'replayed', 'conflict', 'failed')
           AND json_extract(properties, '$.source_commit') IS NOT NULL
           AND json_extract(properties, '$.run_id') IS NOT NULL
           AND json_extract(properties, '$.run_attempt') IS NOT NULL
         ORDER BY id DESC
         LIMIT 10",
    )?
    .bind(AUDIT_COMMAND)
    .bind(product.id())
    .select()
    .await?;

    for row in rows {
        let source_commit: Option<String> = row.try_get(0)?;
        let run_id: Option<i64> = row.try_get(1)?;
        let run_attempt: Option<i64> = row.try_get(2)?;
        let outcome: Option<String> = row.try_get(3)?;
        let recorded_key: Option<String> = row.try_get(4)?;
        let operation_id: Option<String> = row.try_get(5)?;
        let err_code: Option<String> = row.try_get(6)?;
        let recovery_exhausted: i64 = row.try_get(7)?;

        let (Some(source_commit), Some(run_id), Some(run_attempt), Some(outcome)) =
            (source_commit, run_id, run_attempt, outcome)
        else {
            continue;
        };
        if !is_valid_source_commit(&source_commit) || run_id <= 0 {
            continue;
        }
        let Ok(run_attempt) = u32::try_from(run_attempt) else {
            continue;
        };
        if run_attempt == 0 {
            continue;
        }

        match outcome.as_str() {
            "signed" | "replayed" => {
                let (Some(scope), Some(key)) = (caller_scope, recorded_key.as_deref()) else {
                    continue;
                };
                let Some(rec) = idb::find(scope, action::MACOS_APP_SIGN, key).await? else {
                    continue;
                };
                let Some(op) = db::get_operation(rec.operation_id).await? else {
                    continue;
                };
                if op.status == Status::Succeeded {
                    return Ok(Some(SigningWatermark {
                        source_commit,
                        run_id,
                        run_attempt,
                    }));
                }
            }
            "failed"
                if operation_id.is_none()
                    && recovery_exhausted == 0
                    && is_retryable_pre_admission_code(err_code.as_deref()) =>
            {
                // Pre-admission transient failures without a keyed Operation are recoverable, not
                // settled watermarks.
                if let (Some(scope), Some(key)) = (caller_scope, recorded_key.as_deref())
                    && idb::find(scope, action::MACOS_APP_SIGN, key)
                        .await?
                        .is_some()
                {
                    return Ok(Some(SigningWatermark {
                        source_commit,
                        run_id,
                        run_attempt,
                    }));
                }
            }
            "conflict" | "failed" => {
                return Ok(Some(SigningWatermark {
                    source_commit,
                    run_id,
                    run_attempt,
                }));
            }
            _ => {}
        }
    }
    Ok(None)
}

/// Derives the Hub-private retained signing storage root adjacent to `ORBIT_DB`.
pub(crate) fn retention_storage_root(database: &Path) -> Result<PathBuf, SignError> {
    let parent = database.parent().ok_or_else(|| {
        SignError::ValidationFailed("ORBIT_DB path has no parent directory".into())
    })?;
    Ok(parent.join(RETAINED_DIR_NAME))
}

/// Derives the Hub-private temporary download staging directory adjacent to `ORBIT_DB`.
pub(crate) fn staging_storage_root(database: &Path) -> Result<PathBuf, SignError> {
    let parent = database.parent().ok_or_else(|| {
        SignError::ValidationFailed("ORBIT_DB path has no parent directory".into())
    })?;
    Ok(parent.join(STAGING_DIR_NAME))
}

/// Verifies every ancestor directory of `dir` against symlinks, foreign ownership, and unsafe
/// write permissions, then ensures `dir` itself exists as an owner-only `0700` non-symlink
/// directory owned by the current Hub user.
pub(crate) fn ensure_protected_private_dir(dir: &Path) -> Result<(), SignError> {
    validate_normalized_absolute(dir)?;
    let self_uid = current_process_uid()?;

    let parent = dir.parent().ok_or_else(|| {
        SignError::ValidationFailed("private signing directory must have a parent directory".into())
    })?;

    // Walk every ancestor from `/` through `parent` so no symlink or writable foreign directory can
    // sit anywhere above the private retention or staging root.
    let mut current = PathBuf::new();
    for component in parent.components() {
        match component {
            Component::RootDir => current.push(Path::new("/")),
            Component::Normal(segment) => current.push(segment),
            Component::CurDir | Component::ParentDir | Component::Prefix(_) => {
                return Err(SignError::ValidationFailed(
                    "private signing path must be normalized without '.' or '..'".into(),
                ));
            }
        }
        let meta = fs::symlink_metadata(&current).map_err(|err| SignError::TransferFailed {
            code: error_code::OUTPUT_FAILED,
            message: format!("inspect signing ancestor {}: {err}", current.display()),
        })?;
        if meta.file_type().is_symlink() {
            return Err(SignError::TransferFailed {
                code: error_code::OUTPUT_MISMATCH,
                message: format!(
                    "refusing symlinked ancestor {} for private signing storage",
                    current.display()
                ),
            });
        }
        if !meta.is_dir() {
            return Err(SignError::TransferFailed {
                code: error_code::OUTPUT_MISMATCH,
                message: format!(
                    "signing storage ancestor {} is not a directory",
                    current.display()
                ),
            });
        }
        validate_ancestor_ownership_and_mode(&current, meta.uid(), meta.mode(), self_uid)?;
    }

    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(SignError::TransferFailed {
                    code: error_code::OUTPUT_MISMATCH,
                    message: format!(
                        "private signing directory {} must be a real non-symlink directory",
                        dir.display()
                    ),
                });
            }
            validate_leaf_owner_only(dir, meta.uid(), meta.mode(), self_uid)?;
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            let mut builder = DirBuilder::new();
            builder.mode(0o700);
            match builder.create(dir) {
                Ok(()) => {}
                Err(create_err) if create_err.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(create_err) => {
                    return Err(SignError::TransferFailed {
                        code: error_code::OUTPUT_FAILED,
                        message: format!(
                            "create private signing directory {}: {create_err}",
                            dir.display()
                        ),
                    });
                }
            }
            // Strip any setgid bit inherited from parent directories before re-checking.
            fs::set_permissions(dir, Permissions::from_mode(0o700)).map_err(|perm_err| {
                SignError::TransferFailed {
                    code: error_code::OUTPUT_FAILED,
                    message: format!(
                        "set 0700 on private signing directory {}: {perm_err}",
                        dir.display()
                    ),
                }
            })?;
            let meta = fs::symlink_metadata(dir).map_err(|stat_err| SignError::TransferFailed {
                code: error_code::OUTPUT_FAILED,
                message: format!(
                    "verify private signing directory {}: {stat_err}",
                    dir.display()
                ),
            })?;
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(SignError::TransferFailed {
                    code: error_code::OUTPUT_MISMATCH,
                    message: format!(
                        "private signing directory {} changed to non-directory",
                        dir.display()
                    ),
                });
            }
            validate_leaf_owner_only(dir, meta.uid(), meta.mode(), self_uid)?;
        }
        Err(err) => {
            return Err(SignError::TransferFailed {
                code: error_code::OUTPUT_FAILED,
                message: format!("stat private signing directory {}: {err}", dir.display()),
            });
        }
    }

    Ok(())
}

fn validate_normalized_absolute(path: &Path) -> Result<(), SignError> {
    if !path.is_absolute() || path.file_name().is_none() {
        return Err(SignError::ValidationFailed(
            "private signing storage path must be an absolute non-root directory".into(),
        ));
    }
    if path.as_os_str().as_encoded_bytes().contains(&0) {
        return Err(SignError::ValidationFailed(
            "private signing storage path must not contain NUL bytes".into(),
        ));
    }
    for component in path.components() {
        match component {
            Component::RootDir | Component::Normal(_) => {}
            Component::CurDir | Component::ParentDir | Component::Prefix(_) => {
                return Err(SignError::ValidationFailed(
                    "private signing storage path must be normalized without '.' or '..'".into(),
                ));
            }
        }
    }
    Ok(())
}

fn validate_ancestor_ownership_and_mode(
    path: &Path,
    uid: u32,
    raw_mode: u32,
    self_uid: u32,
) -> Result<(), SignError> {
    let perm = raw_mode & 0o7777;
    if uid == 0 {
        // Root-owned system parents (e.g. `/`, `/var`, `/var/lib`, `/opt`, sticky `/tmp` 1777)
        // must never be non-sticky group- or world-writable.
        let writable_by_others = (perm & 0o022) != 0;
        let sticky = (perm & 0o1000) != 0;
        if writable_by_others && !sticky {
            return Err(SignError::TransferFailed {
                code: error_code::OUTPUT_MISMATCH,
                message: format!(
                    "refusing non-sticky writable root ancestor {} (mode {:04o})",
                    path.display(),
                    perm
                ),
            });
        }
        return Ok(());
    }
    if uid == self_uid {
        // Hub-owned parent directories must not grant group or world write access.
        if (perm & 0o022) != 0 {
            return Err(SignError::TransferFailed {
                code: error_code::OUTPUT_MISMATCH,
                message: format!(
                    "refusing group- or world-writable ancestor {} (mode {:04o})",
                    path.display(),
                    perm
                ),
            });
        }
        return Ok(());
    }
    Err(SignError::TransferFailed {
        code: error_code::OUTPUT_MISMATCH,
        message: format!(
            "refusing foreign-owned ancestor {} (uid {uid}, expected 0 or {self_uid})",
            path.display()
        ),
    })
}

fn validate_leaf_owner_only(
    path: &Path,
    uid: u32,
    raw_mode: u32,
    self_uid: u32,
) -> Result<(), SignError> {
    let perm = raw_mode & 0o7777;
    if uid != self_uid {
        return Err(SignError::TransferFailed {
            code: error_code::OUTPUT_MISMATCH,
            message: format!(
                "private signing directory {} is not owned by the current Hub user",
                path.display()
            ),
        });
    }
    if perm != 0o700 {
        return Err(SignError::TransferFailed {
            code: error_code::OUTPUT_MISMATCH,
            message: format!(
                "private signing directory {} must have strict 0700 permissions (got {:04o})",
                path.display(),
                perm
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

/// Verified inner payload and Hub signing binding extracted from a GitHub verified artifact ZIP.
#[derive(Debug)]
pub(crate) struct BoundSigningInput {
    pub artifact: ApprovedArtifact,
    pub input_sha256: Sha256Hex,
    pub input_bytes: u64,
    pub payload_bytes: Vec<u8>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct StationUnsignedManifest {
    schema: u32,
    kind: String,
    version: String,
    tag: Option<String>,
    commit: String,
    repository: String,
    run: StationManifestRun,
    zip: StationManifestZip,
    bundle: StationManifestBundle,
    entries: Vec<StationManifestEntry>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct StationManifestRun {
    id: String,
    attempt: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct StationManifestZip {
    name: String,
    sha256: Sha256Hex,
    bytes: u64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct StationManifestBundle {
    identifier: String,
    #[serde(rename = "shortVersion")]
    short_version: String,
    build: String,
    commit: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct StationManifestEntry {
    path: String,
    #[serde(rename = "type")]
    kind: String,
    mode: u32,
    size: u64,
    #[expect(dead_code, reason = "validated as present in Station manifest schema")]
    sha256: Option<String>,
}

/// Extracts and strictly binds the verified inner unsigned archive from GitHub's outer artifact
/// ZIP using the `zip` crate (same version/features as `orbit-agent`).
///
/// Enforces:
/// - No symlinks, subdirectories, traversal (`..`), absolute paths, duplicate names, or extra
///   entries.
/// - Strict bounded decompression protecting against spoofed headers and ZIP bombs.
/// - Complete Station JSON manifest consistency (`schema`, `kind`, `version`, `tag == null`,
///   `commit`, `repository`, `run.id`, `run.attempt`, `zip.{name,sha256,bytes}`, `bundle.*`) and
///   refusal of the prior `0.7.7` one-time proof commit/digest.
/// - The Darwin Technician app contains only its approved executable in `Contents/MacOS`.
/// - The desktop ZIP matches one complete identity and helper layout with
///   byte-identical pre-sign `conn-cef-helper`/`conn-cef-renderer`, refusal of `unpinned-bootstrap`
///   bundles, and exact `Info.plist` `OrbitCef*` binding against `expected_cef`.
pub(crate) fn extract_and_bind_artifact_zip(
    candidate: &VerifiedCiSigningInput,
    outer_zip_path: &Path,
    expected_cef: Option<&SignedCefRuntimeBinding>,
) -> Result<BoundSigningInput, SignError> {
    if !candidate
        .repository
        .eq_ignore_ascii_case(candidate.product.repository())
    {
        return Err(SignError::PolicyViolation(format!(
            "repository {:?} is not approved for automatic signing of {}",
            candidate.repository,
            candidate.product.id()
        )));
    }
    if !is_valid_source_commit(&candidate.source_commit) {
        return Err(SignError::ValidationFailed(
            "source_commit must be a 40-character lowercase hexadecimal Git SHA".into(),
        ));
    }
    if candidate.source_commit == APPROVED_STATION_PROOF.source_commit {
        return Err(SignError::PolicyViolation(
            "refusing automatic signing on the prior one-time Station 0.7.7 proof commit".into(),
        ));
    }

    let file = File::open(outer_zip_path).map_err(|err| SignError::TransferFailed {
        code: error_code::INPUT_UNAVAILABLE,
        message: format!("open downloaded outer artifact ZIP: {err}"),
    })?;
    let mut archive = zip::ZipArchive::new(file).map_err(|err| {
        SignError::ArchiveInvalid(format!("outer GitHub artifact is not a valid ZIP: {err}"))
    })?;

    match candidate.product {
        SigningProduct::AgentStation => extract_station_outer_zip(candidate, &mut archive),
        SigningProduct::DarwinTechnician => extract_technician_outer_zip(candidate, &mut archive),
        SigningProduct::Commander => {
            extract_commander_outer_zip(candidate, &mut archive, expected_cef)
        }
        SigningProduct::OrbitApp | SigningProduct::RemoteControl => {
            extract_orbit_outer_zip(candidate, &mut archive)
        }
        SigningProduct::Annotator => extract_annotator_outer_zip(candidate, &mut archive),
        SigningProduct::Operator => extract_operator_outer_zip(candidate, &mut archive),
        SigningProduct::Vault => extract_vault_outer_zip(candidate, &mut archive),
        SigningProduct::CommanderIos | SigningProduct::OperatorIos | SigningProduct::VaultIos => {
            Err(SignError::PolicyViolation(format!(
                "{} signing inputs are orchestrated by Polar release, not mini signing",
                candidate.product.id()
            )))
        }
    }
}

fn read_checked_flat_zip_entries(
    archive: &mut zip::ZipArchive<File>,
    expected_count: usize,
    per_entry_limit: impl Fn(&str) -> Result<u64, SignError>,
) -> Result<Vec<(String, Vec<u8>)>, SignError> {
    if archive.len() != expected_count {
        return Err(SignError::ArchiveInvalid(format!(
            "verified outer artifact ZIP must contain exactly {expected_count} entries, got {}",
            archive.len()
        )));
    }

    let mut seen = HashSet::with_capacity(expected_count);
    let mut out = Vec::with_capacity(expected_count);

    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).map_err(|err| {
            SignError::ArchiveInvalid(format!("read outer ZIP entry {index}: {err}"))
        })?;
        let name = entry
            .name()
            .map_err(|err| {
                SignError::ArchiveInvalid(format!("invalid outer ZIP entry name at {index}: {err}"))
            })?
            .into_owned();
        validate_flat_entry_name(&name)?;
        if !seen.insert(name.clone()) {
            return Err(SignError::ArchiveInvalid(format!(
                "duplicate entry {name:?} in outer artifact ZIP"
            )));
        }
        if entry.is_dir() || entry.is_symlink() {
            return Err(SignError::ArchiveInvalid(format!(
                "outer artifact ZIP entry {name:?} must be a regular file"
            )));
        }
        if let Some(mode) = entry.unix_mode() {
            let kind = mode & 0o170_000;
            if kind != 0 && kind != 0o100_000 {
                return Err(SignError::ArchiveInvalid(format!(
                    "outer artifact ZIP entry {name:?} has non-regular unix mode {mode:#o}"
                )));
            }
        }

        let limit = per_entry_limit(&name)?;
        let declared = entry.size();
        if declared == 0 || declared > limit {
            return Err(SignError::ArchiveInvalid(format!(
                "outer artifact ZIP entry {name:?} size {declared} must be within 1..={limit}"
            )));
        }

        let initial_cap = usize::try_from(declared).unwrap_or(0).min(64 * 1024);
        let mut bytes = Vec::with_capacity(initial_cap);
        (&mut entry)
            .take(limit.saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|err| {
                SignError::ArchiveInvalid(format!("extract outer ZIP entry {name:?}: {err}"))
            })?;
        if bytes.is_empty() || bytes.len() as u64 > limit || bytes.len() as u64 != declared {
            return Err(SignError::ArchiveInvalid(format!(
                "outer artifact ZIP entry {name:?} extracted length {} disagreed with bound/header {declared}",
                bytes.len()
            )));
        }
        out.push((name, bytes));
    }

    Ok(out)
}

fn validate_flat_entry_name(name: &str) -> Result<(), SignError> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || name.as_bytes().contains(&0)
        || name.len() > 255
    {
        return Err(SignError::ArchiveInvalid(format!(
            "unsafe outer artifact ZIP entry name {name:?}"
        )));
    }
    Ok(())
}

/// A partially present Portal must never be treated as a helper-free Station.
fn station_manifest_helpers(
    entries: &[StationManifestEntry],
) -> Result<&'static [ApprovedHelper], SignError> {
    let bundle = ReleaseTarget::AgentStation.policy().bundle;
    let portal = ApprovedHelper::FactoryPortal;
    let root = format!("{}/", bundle.bundle_name());
    let app = portal
        .nested_bundle_path()
        .expect("Factory Portal is a nested app");
    let prefix = format!("{app}/");
    let mut present = false;
    let mut executable = false;
    for entry in entries {
        if entry.path == bundle.bundle_name() && entry.kind == "dir" {
            continue;
        }
        let Some(path) = entry.path.strip_prefix(&root) else {
            return Err(SignError::PolicyViolation(
                "unexpected Station bundle root".into(),
            ));
        };
        if !path.starts_with("Contents/Helpers/") {
            if path != bundle.main_executable_path()
                && (path.starts_with("Contents/MacOS/")
                    || (entry.kind == "file" && entry.mode & 0o111 != 0))
            {
                return Err(SignError::PolicyViolation(
                    "unexpected Station executable".into(),
                ));
            }
            continue;
        }
        present = true;
        if path == portal.relative_path() {
            if executable || entry.kind != "file" || entry.size == 0 || entry.mode & 0o111 == 0 {
                return Err(SignError::PolicyViolation(
                    "invalid Station helper executable".into(),
                ));
            }
            executable = true;
        } else if !(path == app && entry.kind == "dir" || path.starts_with(&prefix))
            || path.contains("/Contents/MacOS/")
            || (entry.kind == "file" && entry.mode & 0o111 != 0)
        {
            return Err(SignError::PolicyViolation(
                "unexpected Station helper entry".into(),
            ));
        }
    }
    match (present, executable) {
        (false, _) => Ok(&[]),
        (true, true) => Ok(&[ApprovedHelper::FactoryPortal]),
        (true, false) => Err(SignError::PolicyViolation(
            "Station manifest is missing the helper executable".into(),
        )),
    }
}

fn extract_station_outer_zip(
    candidate: &VerifiedCiSigningInput,
    archive: &mut zip::ZipArchive<File>,
) -> Result<BoundSigningInput, SignError> {
    let max_zip = candidate.product.contract().max_inner_payload_bytes;
    let entries = read_checked_flat_zip_entries(archive, 2, |name| {
        if name.starts_with("conn-server-") && name.ends_with("-macos-arm64-unsigned.json") {
            Ok(MAX_STATION_MANIFEST_BYTES)
        } else if name.starts_with("conn-server-") && name.ends_with("-macos-arm64-unsigned.zip") {
            Ok(max_zip)
        } else {
            Err(SignError::ArchiveInvalid(format!(
                "unexpected file {name:?} in verified Station signing artifact"
            )))
        }
    })?;

    let mut manifest_entry = None;
    let mut zip_entry = None;
    for (name, bytes) in entries {
        if name.ends_with(".json") {
            manifest_entry = Some((name, bytes));
        } else if name.ends_with(".zip") {
            zip_entry = Some((name, bytes));
        }
    }
    let (Some((manifest_name, manifest_bytes)), Some((zip_name, zip_bytes))) =
        (manifest_entry, zip_entry)
    else {
        return Err(SignError::ArchiveInvalid(
            "verified Station signing artifact must contain exactly one unsigned ZIP and one JSON manifest".into(),
        ));
    };

    let manifest: StationUnsignedManifest =
        serde_json::from_slice(&manifest_bytes).map_err(|err| {
            SignError::ValidationFailed(format!(
                "invalid Station unsigned manifest {manifest_name:?}: {err}"
            ))
        })?;

    if manifest.schema != STATION_MANIFEST_SCHEMA || manifest.kind != STATION_MANIFEST_KIND {
        return Err(SignError::PolicyViolation(format!(
            "unexpected Station manifest schema/kind ({}/{:?})",
            manifest.schema, manifest.kind
        )));
    }
    if !is_valid_release_version(&manifest.version) {
        return Err(SignError::ValidationFailed(format!(
            "invalid Station manifest version {:?}",
            manifest.version
        )));
    }
    if manifest.tag.is_some() {
        return Err(SignError::PolicyViolation(
            "Station main-push signing manifest must have tag = null".into(),
        ));
    }
    if manifest.commit != candidate.source_commit {
        return Err(SignError::PolicyViolation(format!(
            "Station manifest commit {:?} does not match verified CI commit {:?}",
            manifest.commit, candidate.source_commit
        )));
    }
    if manifest.repository != APPROVED_REPOSITORY {
        return Err(SignError::PolicyViolation(format!(
            "Station manifest repository {:?} does not match approved {:?}",
            manifest.repository, APPROVED_REPOSITORY
        )));
    }
    if manifest.run.id != candidate.run_id.to_string()
        || manifest.run.attempt != candidate.run_attempt.to_string()
    {
        return Err(SignError::PolicyViolation(format!(
            "Station manifest run {}/{} does not match verified CI run {}/{}",
            manifest.run.id, manifest.run.attempt, candidate.run_id, candidate.run_attempt
        )));
    }

    let expected_zip_name = format!("conn-server-{}-macos-arm64-unsigned.zip", manifest.version);
    let expected_manifest_name =
        format!("conn-server-{}-macos-arm64-unsigned.json", manifest.version);
    if zip_name != expected_zip_name
        || manifest_name != expected_manifest_name
        || manifest.zip.name != expected_zip_name
    {
        return Err(SignError::PolicyViolation(
            "Station artifact filenames disagree with manifest version".into(),
        ));
    }

    let station_policy = ReleaseTarget::AgentStation.policy();
    if !station_policy
        .bundle
        .accepts_bundle_id(&manifest.bundle.identifier)
        || manifest.bundle.short_version != manifest.version
        || manifest.bundle.commit != candidate.source_commit
        || manifest.bundle.build.trim().is_empty()
    {
        return Err(SignError::PolicyViolation(
            "Station manifest bundle metadata disagrees with policy or verified commit".into(),
        ));
    }
    if manifest.entries.is_empty()
        || manifest
            .entries
            .iter()
            .any(|entry| entry.path.contains("_CodeSignature") || entry.kind == "symlink")
    {
        return Err(SignError::PolicyViolation(
            "Station manifest entries failed unsigned bundle invariants".into(),
        ));
    }
    let expected_station_icon = format!(
        "{}/{}",
        station_policy.bundle_name(),
        station_policy.bundle.icon_relative_path()
    );
    if !manifest
        .entries
        .iter()
        .any(|entry| entry.path == expected_station_icon && entry.kind == "file" && entry.size > 0)
    {
        return Err(SignError::PolicyViolation(format!(
            "Station manifest is missing non-empty app icon entry {expected_station_icon:?}"
        )));
    }
    let helpers = station_manifest_helpers(&manifest.entries)?;

    if !zip_bytes.starts_with(&ZIP_LOCAL_HEADER_MAGIC) {
        return Err(SignError::ArchiveInvalid(
            "extracted Station unsigned archive is missing PK local ZIP header".into(),
        ));
    }
    let actual_bytes = zip_bytes.len() as u64;
    if manifest.zip.bytes != actual_bytes {
        return Err(SignError::ArchiveInvalid(format!(
            "Station unsigned ZIP length {actual_bytes} does not match manifest bytes {}",
            manifest.zip.bytes
        )));
    }
    let actual_sha_hex = HEXLOWER.encode(&Sha256::digest(&zip_bytes));
    let actual_sha = Sha256Hex::parse(&actual_sha_hex)
        .ok_or_else(|| SignError::Internal("computed Station SHA-256 invalid".into()))?;
    if !constant_time_eq(
        actual_sha.as_str().as_bytes(),
        manifest.zip.sha256.as_str().as_bytes(),
    ) {
        return Err(SignError::InputDigestMismatch {
            expected: manifest.zip.sha256,
            actual: actual_sha,
        });
    }
    if constant_time_eq(
        actual_sha.as_str().as_bytes(),
        APPROVED_STATION_PROOF.unsigned_sha256.as_bytes(),
    ) {
        return Err(SignError::PolicyViolation(
            "refusing automatic signing on the prior one-time Station 0.7.7 proof digest".into(),
        ));
    }

    let release = ApprovedRelease::new_station(
        APPROVED_REPOSITORY,
        manifest.version,
        candidate.source_commit.clone(),
        actual_sha.clone(),
        helpers,
    )?
    .with_bundle_id(&manifest.bundle.identifier)?;

    Ok(BoundSigningInput {
        artifact: ApprovedArtifact::App(release),
        input_sha256: actual_sha,
        input_bytes: actual_bytes,
        payload_bytes: zip_bytes,
    })
}

fn extract_technician_outer_zip(
    candidate: &VerifiedCiSigningInput,
    archive: &mut zip::ZipArchive<File>,
) -> Result<BoundSigningInput, SignError> {
    let expected_name = format!("orbit-agent-{}-darwin-arm64.zip", candidate.source_commit);
    let max_zip = candidate.product.contract().max_inner_payload_bytes;

    let mut entries = read_checked_flat_zip_entries(archive, 1, |name| {
        if name == expected_name {
            Ok(max_zip)
        } else {
            Err(SignError::ArchiveInvalid(format!(
                "expected single Darwin Technician unsigned ZIP {expected_name:?}, got {name:?}"
            )))
        }
    })?;
    let (_, zip_bytes) = entries.pop().ok_or_else(|| {
        SignError::ArchiveInvalid("missing Darwin Technician unsigned ZIP".into())
    })?;

    if !zip_bytes.starts_with(&ZIP_LOCAL_HEADER_MAGIC) {
        return Err(SignError::ArchiveInvalid(
            "extracted Darwin Technician unsigned archive is missing PK local ZIP header".into(),
        ));
    }

    let (version, identity) = verify_technician_unsigned_zip(&zip_bytes, &candidate.source_commit)?;

    let actual_bytes = zip_bytes.len() as u64;
    let actual_sha_hex = HEXLOWER.encode(&Sha256::digest(&zip_bytes));
    let actual_sha = Sha256Hex::parse(&actual_sha_hex)
        .ok_or_else(|| SignError::Internal("computed Darwin Technician SHA-256 invalid".into()))?;

    let release = ApprovedRelease::new(
        ReleaseTarget::OrbitAgent,
        APPROVED_REPOSITORY,
        version,
        candidate.source_commit.clone(),
        actual_sha.clone(),
    )?
    .with_bundle_id(identity.bundle_id())?;

    Ok(BoundSigningInput {
        artifact: ApprovedArtifact::App(release),
        input_sha256: actual_sha,
        input_bytes: actual_bytes,
        payload_bytes: zip_bytes,
    })
}

fn verify_helper_free_identity(
    bundle: ApprovedBundle,
    plist: &TopLevelPlistValues,
    macos_entries: &BTreeSet<String>,
) -> Result<&'static BundleIdentity, SignError> {
    let value = |key: &str| plist.strings.get(key).map_or("", String::as_str);
    let identity = bundle
        .identity(
            bundle.bundle_name(),
            value("CFBundleIdentifier"),
            value("CFBundleExecutable"),
            &[],
        )
        .ok_or_else(|| SignError::PolicyViolation("unapproved app bundle identity".into()))?;
    if macos_entries.len() != 1 || !macos_entries.contains(identity.executable_name()) {
        return Err(SignError::PolicyViolation(
            "Contents/MacOS does not match approved app executable".into(),
        ));
    }
    Ok(identity)
}

fn verify_technician_unsigned_zip(
    zip_bytes: &[u8],
    expected_commit: &str,
) -> Result<(String, &'static BundleIdentity), SignError> {
    let mut inner = zip::ZipArchive::new(std::io::Cursor::new(zip_bytes)).map_err(|err| {
        SignError::ArchiveInvalid(format!(
            "Darwin Technician inner archive is not a valid ZIP: {err}"
        ))
    })?;
    if inner.is_empty() || inner.len() > MAX_ARCHIVE_ENTRIES {
        return Err(SignError::ArchiveInvalid(format!(
            "Darwin Technician inner ZIP entry count {} must be within 1..={MAX_ARCHIVE_ENTRIES}",
            inner.len()
        )));
    }

    let policy = ReleaseTarget::OrbitAgent.policy();
    let app_prefix = format!("{}/", policy.bundle_name());
    let macos_prefix = format!("{app_prefix}Contents/MacOS/");
    let helpers_prefix = format!("{app_prefix}Contents/Helpers/");
    let info_plist_path = format!("{app_prefix}Contents/Info.plist");
    let icon_path = format!("{app_prefix}{}", policy.bundle.icon_relative_path());

    let mut seen_names = HashSet::with_capacity(inner.len());
    let mut macos_entries = BTreeSet::new();
    let mut info_plist_bytes: Option<Vec<u8>> = None;
    let mut icon_valid = false;

    for index in 0..inner.len() {
        let mut entry = inner.by_index(index).map_err(|err| {
            SignError::ArchiveInvalid(format!(
                "read Darwin Technician inner ZIP entry {index}: {err}"
            ))
        })?;
        let name = entry
            .name()
            .map_err(|err| {
                SignError::ArchiveInvalid(format!(
                    "invalid Darwin Technician inner ZIP entry name at {index}: {err}"
                ))
            })?
            .into_owned();
        if name.is_empty()
            || name.starts_with('/')
            || name.contains('\\')
            || name.as_bytes().contains(&0)
            || name.split('/').any(|seg| seg == "..")
        {
            return Err(SignError::ArchiveInvalid(format!(
                "unsafe path {name:?} in Darwin Technician unsigned ZIP"
            )));
        }
        let folded_name = name.trim_end_matches('/').to_ascii_lowercase();
        if !seen_names.insert(folded_name) {
            return Err(SignError::ArchiveInvalid(format!(
                "duplicate or case-colliding entry {name:?} in Darwin Technician unsigned ZIP"
            )));
        }
        if entry.is_symlink() {
            return Err(SignError::ArchiveInvalid(format!(
                "symlink entry {name:?} refused in Darwin Technician unsigned ZIP"
            )));
        }
        if let Some(mode) = entry.unix_mode() {
            let kind = mode & 0o170_000;
            if kind != 0 && kind != 0o100_000 && kind != 0o040_000 {
                return Err(SignError::ArchiveInvalid(format!(
                    "non-regular entry {name:?} (mode {mode:#o}) in Darwin Technician unsigned ZIP"
                )));
            }
        }
        if name.contains("_CodeSignature") {
            return Err(SignError::PolicyViolation(format!(
                "unsigned Darwin Technician ZIP unexpectedly contains code signature metadata {name:?}"
            )));
        }
        if name
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .is_some_and(|leaf| leaf.starts_with("._"))
        {
            return Err(SignError::ArchiveInvalid(format!(
                "AppleDouble entry {name:?} refused in Darwin Technician unsigned ZIP"
            )));
        }
        if name != policy.bundle_name() && !name.starts_with(&app_prefix) {
            return Err(SignError::ArchiveInvalid(format!(
                "unexpected top-level entry {name:?} outside {app_prefix:?} in Darwin Technician unsigned ZIP"
            )));
        }
        if name.starts_with(&helpers_prefix) && name != helpers_prefix {
            return Err(SignError::PolicyViolation(
                "unexpected nested helper in helper-free app".into(),
            ));
        }
        if entry.is_dir() {
            continue;
        }

        if let Some(rel) = name.strip_prefix(&macos_prefix) {
            if rel.is_empty() || rel.contains('/') {
                return Err(SignError::PolicyViolation(format!(
                    "unexpected nested path {name:?} under Contents/MacOS/"
                )));
            }
            let declared = entry.size();
            if declared == 0 || declared > MAX_BINARY_EXTRACTED_BYTES {
                return Err(SignError::ArchiveInvalid(format!(
                    "Darwin Technician executable {name:?} size {declared} must be within 1..={MAX_BINARY_EXTRACTED_BYTES}"
                )));
            }
            macos_entries.insert(rel.to_owned());
        } else if name == info_plist_path {
            let declared = entry.size();
            if declared == 0 || declared > MAX_COMMANDER_INFO_PLIST_BYTES {
                return Err(SignError::ArchiveInvalid(format!(
                    "Darwin Technician Info.plist size {declared} must be within 1..={MAX_COMMANDER_INFO_PLIST_BYTES}"
                )));
            }
            let mut raw = Vec::with_capacity(usize::try_from(declared).unwrap_or(0));
            (&mut entry)
                .take(MAX_COMMANDER_INFO_PLIST_BYTES.saturating_add(1))
                .read_to_end(&mut raw)
                .map_err(|err| {
                    SignError::ArchiveInvalid(format!("read Darwin Technician Info.plist: {err}"))
                })?;
            if raw.len() as u64 != declared {
                return Err(SignError::ArchiveInvalid(
                    "Darwin Technician Info.plist extracted length disagreed with ZIP header"
                        .into(),
                ));
            }
            info_plist_bytes = Some(raw);
        } else if name == icon_path {
            let declared = entry.size();
            if !(8..=MAX_ARCHIVE_BYTES).contains(&declared) {
                return Err(SignError::PolicyViolation(format!(
                    "Darwin Technician app icon {icon_path:?} size {declared} must be valid and within bounds"
                )));
            }
            let mut probe = [0u8; 4];
            entry.read_exact(&mut probe).map_err(|err| {
                SignError::ArchiveInvalid(format!(
                    "read Darwin Technician app icon {icon_path:?}: {err}"
                ))
            })?;
            if &probe != b"icns" {
                return Err(SignError::PolicyViolation(format!(
                    "Darwin Technician app icon {icon_path:?} is missing 'icns' header magic"
                )));
            }
            icon_valid = true;
        }
    }

    if !icon_valid {
        return Err(SignError::PolicyViolation(format!(
            "Darwin Technician unsigned ZIP is missing required app icon {icon_path}"
        )));
    }

    let Some(plist_raw) = info_plist_bytes else {
        return Err(SignError::ArchiveInvalid(format!(
            "Darwin Technician unsigned ZIP is missing {info_plist_path}"
        )));
    };
    let plist_xml = std::str::from_utf8(&plist_raw).map_err(|_| {
        SignError::PolicyViolation("Darwin Technician Info.plist is not valid UTF-8 XML".into())
    })?;
    let plist = parse_top_level_plist_values(plist_xml)?;

    let require_str = |key: &str, want: &str| -> Result<(), SignError> {
        match plist.strings.get(key).map(String::as_str) {
            Some(actual) if actual == want => Ok(()),
            Some(actual) => Err(SignError::PolicyViolation(format!(
                "Darwin Technician Info.plist {key} ({actual:?}) does not match expected {want:?}"
            ))),
            None => Err(SignError::PolicyViolation(format!(
                "Darwin Technician Info.plist is missing required string key {key}"
            ))),
        }
    };
    let identity = verify_helper_free_identity(policy.bundle, &plist, &macos_entries)?;
    require_str("CFBundleName", "Orbit Agent")?;
    require_str("CFBundleDisplayName", "Orbit Agent")?;
    require_str("CFBundlePackageType", "APPL")?;
    require_str(policy.bundle.source_commit_plist_key(), expected_commit)?;
    match plist.strings.get("CFBundleIconFile").map(String::as_str) {
        Some(actual) if policy.bundle.matches_icon_plist_value(actual) => {}
        Some(actual) => {
            return Err(SignError::PolicyViolation(format!(
                "Darwin Technician Info.plist CFBundleIconFile ({actual:?}) does not match expected {:?}",
                policy.bundle.icon_name()
            )));
        }
        None => {
            return Err(SignError::PolicyViolation(
                "Darwin Technician Info.plist is missing required string key CFBundleIconFile"
                    .into(),
            ));
        }
    }

    let version = plist
        .strings
        .get("CFBundleShortVersionString")
        .map(String::as_str)
        .ok_or_else(|| {
            SignError::PolicyViolation(
                "Darwin Technician Info.plist is missing required string key CFBundleShortVersionString"
                    .into(),
            )
        })?;
    if !is_valid_release_version(version) {
        return Err(SignError::ValidationFailed(format!(
            "Darwin Technician Info.plist CFBundleShortVersionString ({version:?}) is not a valid semantic version"
        )));
    }

    for key in &plist.present_keys {
        let lower = key.to_ascii_lowercase();
        if key != policy.bundle.source_commit_plist_key()
            && (lower.starts_with("orbit")
                || lower.contains("cef")
                || lower.contains("chromium")
                || lower.contains("bootstrap"))
        {
            return Err(SignError::PolicyViolation(format!(
                "Darwin Technician Info.plist contains disallowed key {key:?}"
            )));
        }
    }

    Ok((version.to_owned(), identity))
}

fn extract_commander_outer_zip(
    candidate: &VerifiedCiSigningInput,
    archive: &mut zip::ZipArchive<File>,
    expected_cef: Option<&SignedCefRuntimeBinding>,
) -> Result<BoundSigningInput, SignError> {
    let Some(expected_cef) = expected_cef else {
        return Err(SignError::PolicyViolation(
            "Commander signing requires a verified published Chromium runtime binding".into(),
        ));
    };
    expected_cef
        .validate()
        .map_err(SignError::PolicyViolation)?;

    let max_zip = candidate.product.contract().max_inner_payload_bytes;
    let mut entries = read_checked_flat_zip_entries(archive, 1, |name| {
        if name.starts_with("conn-gpui-") && name.ends_with("-macos-arm64-unsigned.zip") {
            Ok(max_zip)
        } else {
            Err(SignError::ArchiveInvalid(format!(
                "unexpected file {name:?} in verified Commander signing artifact"
            )))
        }
    })?;
    let (zip_name, zip_bytes) = entries
        .pop()
        .ok_or_else(|| SignError::ArchiveInvalid("missing Commander unsigned ZIP".into()))?;

    let version = zip_name
        .strip_prefix("conn-gpui-")
        .and_then(|rest| rest.strip_suffix("-macos-arm64-unsigned.zip"))
        .ok_or_else(|| {
            SignError::ArchiveInvalid(format!("unexpected Commander ZIP name {zip_name:?}"))
        })?
        .to_owned();
    if !is_valid_release_version(&version) {
        return Err(SignError::ValidationFailed(format!(
            "invalid Commander release version {version:?} in {zip_name:?}"
        )));
    }
    if !zip_bytes.starts_with(&ZIP_LOCAL_HEADER_MAGIC) {
        return Err(SignError::ArchiveInvalid(
            "extracted Commander unsigned archive is missing PK local ZIP header".into(),
        ));
    }

    let (identity, helpers) = verify_commander_unsigned_zip(
        &zip_bytes,
        &version,
        &candidate.source_commit,
        expected_cef,
    )?;

    let actual_bytes = zip_bytes.len() as u64;
    let actual_sha_hex = HEXLOWER.encode(&Sha256::digest(&zip_bytes));
    let actual_sha = Sha256Hex::parse(&actual_sha_hex)
        .ok_or_else(|| SignError::Internal("computed Commander SHA-256 invalid".into()))?;
    let release = ApprovedRelease::new_commander(
        APPROVED_REPOSITORY,
        version,
        candidate.source_commit.clone(),
        actual_sha.clone(),
        expected_cef.clone(),
        helpers,
    )?
    .with_bundle_id(identity.bundle_id())?;

    Ok(BoundSigningInput {
        artifact: ApprovedArtifact::App(release),
        input_sha256: actual_sha,
        input_bytes: actual_bytes,
        payload_bytes: zip_bytes,
    })
}

/// Reads one Commander CEF helper entry fully, bounded, and returns its `(length, SHA-256)`.
fn digest_commander_helper(
    entry: &mut zip::read::ZipFile<'_, std::io::Cursor<&[u8]>>,
    rel: &str,
) -> Result<(u64, [u8; 32]), SignError> {
    let declared = entry.size();
    if declared == 0 || declared > MAX_ARCHIVE_BYTES {
        return Err(SignError::ArchiveInvalid(format!(
            "Commander helper {rel:?} size {declared} is out of bounds"
        )));
    }
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    let mut limited = entry.take(MAX_ARCHIVE_BYTES.saturating_add(1));
    loop {
        let read = limited.read(&mut buf).map_err(|err| {
            SignError::ArchiveInvalid(format!("read Commander helper {rel:?}: {err}"))
        })?;
        if read == 0 {
            break;
        }
        total = total.saturating_add(read as u64);
        if total > MAX_ARCHIVE_BYTES {
            return Err(SignError::ArchiveInvalid(format!(
                "Commander helper {rel:?} exceeded size bound"
            )));
        }
        hasher.update(&buf[..read]);
    }
    if total != declared {
        return Err(SignError::ArchiveInvalid(format!(
            "Commander helper {rel:?} extracted length {total} disagreed with header {declared}"
        )));
    }
    Ok((total, hasher.finalize().into()))
}

/// Requires the two digests of one `conn-web` helper pair to be present, non-empty, and equal.
fn require_identical_cef_helpers(
    helper: Option<(u64, [u8; 32])>,
    renderer: Option<(u64, [u8; 32])>,
    location: &str,
) -> Result<(), SignError> {
    match (helper, renderer) {
        (Some((len_a, sha_a)), Some((len_b, sha_b)))
            if len_a > 0 && len_a == len_b && constant_time_eq(&sha_a, &sha_b) =>
        {
            Ok(())
        }
        _ => Err(SignError::PolicyViolation(format!(
            "Commander {location} conn-cef-helper and conn-cef-renderer must be non-empty and byte-identical pre-sign"
        ))),
    }
}

/// Verifies one complete desktop identity and returns its inside-out helper order.
fn verify_commander_unsigned_zip(
    zip_bytes: &[u8],
    expected_version: &str,
    expected_commit: &str,
    expected_cef: &SignedCefRuntimeBinding,
) -> Result<(&'static BundleIdentity, &'static [ApprovedHelper]), SignError> {
    let mut inner = zip::ZipArchive::new(std::io::Cursor::new(zip_bytes)).map_err(|err| {
        SignError::ArchiveInvalid(format!("Commander inner archive is not a valid ZIP: {err}"))
    })?;
    if inner.is_empty() || inner.len() > MAX_ARCHIVE_ENTRIES {
        return Err(SignError::ArchiveInvalid(format!(
            "Commander inner ZIP entry count {} must be within 1..={MAX_ARCHIVE_ENTRIES}",
            inner.len()
        )));
    }

    let policy = ReleaseTarget::Commander.policy();
    // Every entry below must share this root. It selects the helper paths and
    // identifiers before we read either plist.
    let first = inner
        .file_names()
        .next()
        .and_then(Result::ok)
        .map(std::borrow::Cow::into_owned)
        .ok_or_else(|| SignError::ArchiveInvalid("missing desktop archive root".into()))?;
    let root = first.split('/').next().unwrap_or_default();
    let identity = policy
        .bundle
        .identities()
        .iter()
        .find(|identity| identity.names().contains(&root))
        .ok_or_else(|| SignError::ArchiveInvalid("unexpected desktop archive root".into()))?;
    let display = root.trim_end_matches(".app");
    let app_prefix = format!("{root}/");
    let host = identity
        .helper(ApprovedHelper::ConnCefHost)
        .ok_or_else(|| SignError::PolicyViolation("missing CEF host policy".into()))?;
    let macos_prefix = format!("{app_prefix}Contents/MacOS/");
    let info_plist_path = format!("{app_prefix}Contents/Info.plist");
    let icon_path = format!("{app_prefix}{}", policy.bundle.icon_relative_path());
    let helpers_prefix = format!("{app_prefix}Contents/Helpers/");
    let host_prefix = format!(
        "{app_prefix}{}/",
        host.nested_bundle_path.expect("CEF host is a nested app")
    );
    let host_macos_prefix = format!("{host_prefix}Contents/MacOS/");
    let host_info_plist_path = format!("{host_prefix}Contents/Info.plist");

    let mut seen_names = HashSet::with_capacity(inner.len());
    let mut executables = BTreeSet::new();
    let mut info_plist_bytes: Option<Vec<u8>> = None;
    let mut icon_present = false;
    let mut cef_helper_digest: Option<(u64, [u8; 32])> = None;
    let mut cef_renderer_digest: Option<(u64, [u8; 32])> = None;
    let mut host_present = false;
    let mut host_info_plist_bytes: Option<Vec<u8>> = None;
    let mut host_cef_helper_digest: Option<(u64, [u8; 32])> = None;
    let mut host_cef_renderer_digest: Option<(u64, [u8; 32])> = None;

    for index in 0..inner.len() {
        let mut entry = inner.by_index(index).map_err(|err| {
            SignError::ArchiveInvalid(format!("read Commander inner ZIP entry {index}: {err}"))
        })?;
        let name = entry
            .name()
            .map_err(|err| {
                SignError::ArchiveInvalid(format!(
                    "invalid Commander inner ZIP entry name at {index}: {err}"
                ))
            })?
            .into_owned();
        if name.is_empty()
            || name.starts_with('/')
            || name.contains('\\')
            || name.as_bytes().contains(&0)
            || name.split('/').any(|seg| seg == "..")
        {
            return Err(SignError::ArchiveInvalid(format!(
                "unsafe path {name:?} in Commander unsigned ZIP"
            )));
        }
        if !seen_names.insert(name.clone()) {
            return Err(SignError::ArchiveInvalid(format!(
                "duplicate entry {name:?} in Commander unsigned ZIP"
            )));
        }
        if entry.is_symlink() {
            return Err(SignError::ArchiveInvalid(format!(
                "symlink entry {name:?} refused in Commander unsigned ZIP"
            )));
        }
        if let Some(mode) = entry.unix_mode() {
            let kind = mode & 0o170_000;
            if kind != 0 && kind != 0o100_000 && kind != 0o040_000 {
                return Err(SignError::ArchiveInvalid(format!(
                    "non-regular entry {name:?} (mode {mode:#o}) in Commander unsigned ZIP"
                )));
            }
        }
        if name.contains("_CodeSignature") {
            return Err(SignError::PolicyViolation(format!(
                "unsigned Commander ZIP unexpectedly contains code signature metadata {name:?}"
            )));
        }
        if name
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .is_some_and(|leaf| leaf.starts_with("._"))
        {
            return Err(SignError::ArchiveInvalid(format!(
                "AppleDouble entry {name:?} refused in Commander unsigned ZIP"
            )));
        }
        if name != root && !name.starts_with(&app_prefix) {
            return Err(SignError::ArchiveInvalid(format!(
                "unexpected top-level entry {name:?} outside {app_prefix:?} in Commander unsigned ZIP"
            )));
        }
        if name == host_prefix || name.starts_with(&host_prefix) {
            host_present = true;
        } else if name.starts_with(&helpers_prefix) && name != helpers_prefix {
            return Err(SignError::PolicyViolation(format!(
                "unexpected Contents/Helpers entry {name:?} outside the nested Commander CEF host bundle"
            )));
        }
        if entry.is_dir() {
            for (prefix, location) in [
                (&macos_prefix, "Contents/MacOS/"),
                (&host_macos_prefix, "Commander CEF Host.app Contents/MacOS/"),
            ] {
                if name
                    .strip_prefix(prefix.as_str())
                    .is_some_and(|rel| !rel.is_empty())
                {
                    return Err(SignError::PolicyViolation(format!(
                        "unexpected directory {name:?} under {location}"
                    )));
                }
            }
            continue;
        }

        if let Some(rel) = name.strip_prefix(&macos_prefix) {
            if rel.is_empty() || rel.contains('/') {
                return Err(SignError::PolicyViolation(format!(
                    "unexpected nested path {name:?} under Contents/MacOS/"
                )));
            }
            executables.insert(name[app_prefix.len()..].to_owned());
            match rel {
                "conn-cef-helper" => {
                    cef_helper_digest = Some(digest_commander_helper(&mut entry, rel)?);
                }
                "conn-cef-renderer" => {
                    cef_renderer_digest = Some(digest_commander_helper(&mut entry, rel)?);
                }
                COMMANDER_PANEL_SERVICE_ENTRY => {
                    // Bounded read proves the optional daemon is non-empty and matches its header.
                    digest_commander_helper(&mut entry, rel)?;
                }
                _ => {}
            }
        } else if let Some(rel) = name.strip_prefix(&host_macos_prefix) {
            if rel.is_empty() || rel.contains('/') {
                return Err(SignError::PolicyViolation(format!(
                    "unexpected nested path {name:?} under Commander CEF Host.app Contents/MacOS/"
                )));
            }
            if rel == COMMANDER_PANEL_SERVICE_ENTRY {
                return Err(SignError::PolicyViolation(format!(
                    "{COMMANDER_PANEL_SERVICE_ENTRY} is only permitted in the outer Commander.app Contents/MacOS/, not inside the nested Commander CEF Host.app ({name:?})"
                )));
            }
            executables.insert(name[app_prefix.len()..].to_owned());
            match rel {
                "conn-cef-helper" => {
                    host_cef_helper_digest = Some(digest_commander_helper(&mut entry, rel)?);
                }
                "conn-cef-renderer" => {
                    host_cef_renderer_digest = Some(digest_commander_helper(&mut entry, rel)?);
                }
                _ => {}
            }
        } else if name == host_info_plist_path {
            let declared = entry.size();
            if declared == 0 || declared > MAX_COMMANDER_CEF_HOST_INFO_PLIST_BYTES {
                return Err(SignError::ArchiveInvalid(format!(
                    "Commander CEF Host.app Info.plist size {declared} must be within 1..={MAX_COMMANDER_CEF_HOST_INFO_PLIST_BYTES}"
                )));
            }
            let mut raw = Vec::with_capacity(usize::try_from(declared).unwrap_or(0));
            (&mut entry)
                .take(MAX_COMMANDER_CEF_HOST_INFO_PLIST_BYTES.saturating_add(1))
                .read_to_end(&mut raw)
                .map_err(|err| {
                    SignError::ArchiveInvalid(format!(
                        "read Commander CEF Host.app Info.plist: {err}"
                    ))
                })?;
            if raw.len() as u64 != declared {
                return Err(SignError::ArchiveInvalid(
                    "Commander CEF Host.app Info.plist extracted length disagreed with ZIP header"
                        .into(),
                ));
            }
            host_info_plist_bytes = Some(raw);
        } else if name == info_plist_path {
            let declared = entry.size();
            if declared == 0 || declared > MAX_COMMANDER_INFO_PLIST_BYTES {
                return Err(SignError::ArchiveInvalid(format!(
                    "Commander Info.plist size {declared} must be within 1..={MAX_COMMANDER_INFO_PLIST_BYTES}"
                )));
            }
            let mut raw = Vec::with_capacity(usize::try_from(declared).unwrap_or(0));
            (&mut entry)
                .take(MAX_COMMANDER_INFO_PLIST_BYTES.saturating_add(1))
                .read_to_end(&mut raw)
                .map_err(|err| {
                    SignError::ArchiveInvalid(format!("read Commander Info.plist: {err}"))
                })?;
            if raw.len() as u64 != declared {
                return Err(SignError::ArchiveInvalid(
                    "Commander Info.plist extracted length disagreed with ZIP header".into(),
                ));
            }
            info_plist_bytes = Some(raw);
        } else if name == icon_path {
            let declared = entry.size();
            if declared == 0 || declared > MAX_ARCHIVE_BYTES {
                return Err(SignError::PolicyViolation(format!(
                    "Commander app icon {icon_path:?} size {declared} must be non-empty and within bounds"
                )));
            }
            let mut probe = [0u8; 1];
            let read = entry.read(&mut probe).map_err(|err| {
                SignError::ArchiveInvalid(format!("read Commander app icon {icon_path:?}: {err}"))
            })?;
            if read == 0 {
                return Err(SignError::ArchiveInvalid(format!(
                    "Commander app icon {icon_path:?} extracted empty despite header size {declared}"
                )));
            }
            icon_present = true;
        }
    }

    if !icon_present {
        return Err(SignError::PolicyViolation(format!(
            "Commander unsigned ZIP is missing required app icon {icon_path}"
        )));
    }

    if !executables.remove(identity.main_executable_path()) {
        return Err(SignError::PolicyViolation(
            "missing approved desktop executable".into(),
        ));
    }
    let helpers = identity
        .helper_layouts()
        .iter()
        .copied()
        .find(|layout| {
            layout.contains(&ApprovedHelper::ConnCefHost) == host_present
                && layout.len() == executables.len()
                && layout.iter().all(|&role| {
                    identity
                        .helper(role)
                        .is_some_and(|helper| executables.contains(helper.relative_path))
                })
        })
        .ok_or_else(|| {
            SignError::PolicyViolation(
                "desktop executables do not match one approved CEF layout".into(),
            )
        })?;
    if host_present {
        require_identical_cef_helpers(
            host_cef_helper_digest,
            host_cef_renderer_digest,
            "CEF Host.app",
        )?;
        verify_commander_cef_host_info_plist(host_info_plist_bytes.as_deref(), host)?;
    } else {
        require_identical_cef_helpers(cef_helper_digest, cef_renderer_digest, "flat")?;
    }

    let Some(plist_raw) = info_plist_bytes else {
        return Err(SignError::ArchiveInvalid(format!(
            "Commander unsigned ZIP is missing {info_plist_path}"
        )));
    };
    let plist_xml = std::str::from_utf8(&plist_raw).map_err(|_| {
        SignError::PolicyViolation("Commander Info.plist is not valid UTF-8 XML".into())
    })?;
    let plist = parse_top_level_plist_values(plist_xml)?;

    let require_str = |key: &str, want: &str| -> Result<(), SignError> {
        match plist.strings.get(key).map(String::as_str) {
            Some(actual) if actual == want => Ok(()),
            Some(actual) => Err(SignError::PolicyViolation(format!(
                "Commander Info.plist {key} ({actual:?}) does not match expected {want:?}"
            ))),
            None => Err(SignError::PolicyViolation(format!(
                "Commander Info.plist is missing required string key {key}"
            ))),
        }
    };
    require_str("CFBundleIdentifier", identity.bundle_id())?;
    require_str("CFBundleExecutable", identity.executable_name())?;
    require_str("CFBundleName", display)?;
    require_str("CFBundleDisplayName", display)?;
    require_str("CFBundlePackageType", "APPL")?;
    require_str("CFBundleShortVersionString", expected_version)?;
    require_str(policy.bundle.source_commit_plist_key(), expected_commit)?;
    match plist.strings.get("CFBundleIconFile").map(String::as_str) {
        Some(actual) if policy.bundle.matches_icon_plist_value(actual) => {}
        Some(actual) => {
            return Err(SignError::PolicyViolation(format!(
                "Commander Info.plist CFBundleIconFile ({actual:?}) does not match expected {:?}",
                policy.bundle.icon_name()
            )));
        }
        None => {
            return Err(SignError::PolicyViolation(
                "Commander Info.plist is missing required string key CFBundleIconFile".into(),
            ));
        }
    }

    // Strictly reject `unpinned-bootstrap` bundles (missing all three OrbitCef* keys), partial
    // pins, or any bundle whose OrbitCef* keys disagree with the Hub's verified published
    // Chromium runtime.
    let has_cef_ver = plist.present_keys.contains(ORBIT_CEF_VERSION_PLIST_KEY);
    let has_cef_sha = plist
        .present_keys
        .contains(ORBIT_CEF_ARCHIVE_SHA256_PLIST_KEY);
    let has_cef_bytes = plist
        .present_keys
        .contains(ORBIT_CEF_ARCHIVE_BYTES_PLIST_KEY);
    if !has_cef_ver && !has_cef_sha && !has_cef_bytes {
        return Err(SignError::PolicyViolation(
            "refusing unpinned-bootstrap Commander bundle without OrbitCef* Info.plist pins; requires a new eligible pinned main build".into(),
        ));
    }
    if !(has_cef_ver && has_cef_sha && has_cef_bytes) {
        return Err(SignError::PolicyViolation(
            "Commander Info.plist contains incomplete OrbitCef* runtime pins".into(),
        ));
    }
    for key in &plist.present_keys {
        if key.starts_with("OrbitCef")
            && key != ORBIT_CEF_VERSION_PLIST_KEY
            && key != ORBIT_CEF_ARCHIVE_SHA256_PLIST_KEY
            && key != ORBIT_CEF_ARCHIVE_BYTES_PLIST_KEY
        {
            return Err(SignError::PolicyViolation(format!(
                "Commander Info.plist contains unexpected OrbitCef* key {key:?}"
            )));
        }
    }

    require_str(ORBIT_CEF_VERSION_PLIST_KEY, &expected_cef.cef_version)?;
    let Some(plist_sha) = plist.strings.get(ORBIT_CEF_ARCHIVE_SHA256_PLIST_KEY) else {
        return Err(SignError::PolicyViolation(format!(
            "Commander Info.plist {ORBIT_CEF_ARCHIVE_SHA256_PLIST_KEY} must be a string"
        )));
    };
    if !constant_time_eq(
        plist_sha.as_bytes(),
        expected_cef.archive_sha256.as_str().as_bytes(),
    ) {
        return Err(SignError::PolicyViolation(
            "Commander Info.plist OrbitCefArchiveSha256 disagreed with Hub verified published Chromium runtime".into(),
        ));
    }
    let Some(&plist_bytes) = plist.integers.get(ORBIT_CEF_ARCHIVE_BYTES_PLIST_KEY) else {
        return Err(SignError::PolicyViolation(format!(
            "Commander Info.plist {ORBIT_CEF_ARCHIVE_BYTES_PLIST_KEY} must be an integer"
        )));
    };
    if u64::try_from(plist_bytes).ok() != Some(expected_cef.archive_bytes) {
        return Err(SignError::PolicyViolation(format!(
            "Commander Info.plist OrbitCefArchiveBytes ({plist_bytes}) disagreed with Hub verified published Chromium runtime ({})",
            expected_cef.archive_bytes
        )));
    }
    Ok((identity, helpers))
}

/// The nested CEF host must belong to the same identity as its enclosing desktop app.
fn verify_commander_cef_host_info_plist(
    raw: Option<&[u8]>,
    host: HelperIdentity,
) -> Result<(), SignError> {
    let Some(raw) = raw else {
        return Err(SignError::PolicyViolation(
            "Commander CEF Host.app is missing Contents/Info.plist".into(),
        ));
    };
    let xml = std::str::from_utf8(raw).map_err(|_| {
        SignError::PolicyViolation(
            "Commander CEF Host.app Info.plist is not valid UTF-8 XML".into(),
        )
    })?;
    let plist = parse_top_level_plist_values(xml)?;
    let executable = host.relative_path.rsplit('/').next().unwrap_or_default();
    for (key, want) in [
        ("CFBundleIdentifier", host.identifier),
        ("CFBundleExecutable", executable),
        ("CFBundlePackageType", "APPL"),
    ] {
        match plist.strings.get(key).map(String::as_str) {
            Some(actual) if actual == want => {}
            Some(actual) => {
                return Err(SignError::PolicyViolation(format!(
                    "Commander CEF Host.app Info.plist {key} ({actual:?}) does not match expected {want:?}"
                )));
            }
            None => {
                return Err(SignError::PolicyViolation(format!(
                    "Commander CEF Host.app Info.plist is missing required string key {key}"
                )));
            }
        }
    }
    Ok(())
}

fn extract_orbit_outer_zip(
    candidate: &VerifiedCiSigningInput,
    archive: &mut zip::ZipArchive<File>,
) -> Result<BoundSigningInput, SignError> {
    let (target, prefix) = match candidate.product {
        SigningProduct::RemoteControl => (ReleaseTarget::RemoteControl, "orbit-remote-control-"),
        SigningProduct::OrbitApp => (ReleaseTarget::OrbitApp, "orbit-"),
        _ => {
            return Err(SignError::PolicyViolation(
                "unexpected Orbit app product".into(),
            ));
        }
    };
    let max_zip = candidate.product.contract().max_inner_payload_bytes;
    let mut entries = read_checked_flat_zip_entries(archive, 1, |name| {
        if name.starts_with(prefix) && name.ends_with("-macos-arm64-unsigned.zip") {
            Ok(max_zip)
        } else {
            Err(SignError::ArchiveInvalid(format!(
                "unexpected file {name:?} in verified Orbit signing artifact"
            )))
        }
    })?;
    let (zip_name, zip_bytes) = entries
        .pop()
        .ok_or_else(|| SignError::ArchiveInvalid("missing Orbit unsigned ZIP".into()))?;

    let version = zip_name
        .strip_prefix(prefix)
        .and_then(|rest| rest.strip_suffix("-macos-arm64-unsigned.zip"))
        .ok_or_else(|| {
            SignError::ArchiveInvalid(format!("unexpected Orbit ZIP name {zip_name:?}"))
        })?
        .to_owned();
    if !is_valid_release_version(&version) {
        return Err(SignError::ValidationFailed(format!(
            "invalid Orbit release version {version:?} in {zip_name:?}"
        )));
    }
    if !zip_bytes.starts_with(&ZIP_LOCAL_HEADER_MAGIC) {
        return Err(SignError::ArchiveInvalid(
            "extracted Orbit unsigned archive is missing PK local ZIP header".into(),
        ));
    }

    if target == ReleaseTarget::RemoteControl {
        verify_remote_control_zip(&zip_bytes, &version, &candidate.source_commit)?;
    } else {
        verify_orbit_unsigned_zip(&zip_bytes, &version, &candidate.source_commit)?;
    }

    let actual_bytes = zip_bytes.len() as u64;
    let actual_sha_hex = HEXLOWER.encode(&Sha256::digest(&zip_bytes));
    let actual_sha = Sha256Hex::parse(&actual_sha_hex)
        .ok_or_else(|| SignError::Internal("computed Orbit SHA-256 invalid".into()))?;
    let release = ApprovedRelease::new(
        target,
        APPROVED_REPOSITORY,
        version,
        candidate.source_commit.clone(),
        actual_sha.clone(),
    )?;

    Ok(BoundSigningInput {
        artifact: ApprovedArtifact::App(release),
        input_sha256: actual_sha,
        input_bytes: actual_bytes,
        payload_bytes: zip_bytes,
    })
}

/// Remote Control has two launchd services and no icon. The verified CI artifact
/// binds the source commit to these exact bytes even when no plist stamp is present.
fn verify_remote_control_zip(bytes: &[u8], version: &str, commit: &str) -> Result<(), SignError> {
    let bundle = ReleaseTarget::RemoteControl.policy().bundle;
    let helper = ApprovedHelper::RemoteControlHelper;
    let root = bundle.bundle_name();
    let nested = helper
        .nested_bundle_path()
        .ok_or_else(|| SignError::Internal("missing Remote Control helper path".into()))?;
    let helper_exe = helper
        .relative_path()
        .rsplit('/')
        .next()
        .unwrap_or_default();
    enum Member {
        Info(&'static str, &'static str),
        Executable,
        LaunchAgent(RemoteControlLaunchAgent),
    }
    let mut files = BTreeMap::new();
    for (base, id, exe, role) in [
        (
            root.to_owned(),
            bundle.bundle_id(),
            bundle.executable_name(),
            RemoteControlLaunchAgent::Service,
        ),
        (
            format!("{root}/{nested}"),
            helper.identifier(),
            helper_exe,
            RemoteControlLaunchAgent::Helper,
        ),
    ] {
        files.insert(format!("{base}/Contents/Info.plist"), Member::Info(id, exe));
        files.insert(format!("{base}/Contents/MacOS/{exe}"), Member::Executable);
        files.insert(
            format!("{base}/Contents/Resources/{id}.plist"),
            Member::LaunchAgent(role),
        );
    }
    let invalid =
        || SignError::PolicyViolation("unexpected Remote Control bundle inventory".into());
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes))
        .map_err(|_| SignError::ArchiveInvalid("invalid Remote Control ZIP".into()))?;
    if archive.len() > MAX_ARCHIVE_ENTRIES {
        return Err(invalid());
    }
    let mut directories = HashSet::new();
    for path in files.keys() {
        for (index, _) in path.match_indices('/') {
            directories.insert(path[..=index].to_owned());
        }
    }
    for index in 0..archive.len() {
        let entry = archive.by_index(index).map_err(|_| invalid())?;
        let name = entry.name().map_err(|_| invalid())?.into_owned();
        if entry.is_symlink() {
            return Err(invalid());
        }
        if entry.is_dir() && directories.remove(&name) {
            continue;
        }
        let member = files.remove(&name).ok_or_else(invalid)?;
        let mode = entry.unix_mode().ok_or_else(invalid)?;
        if entry.size() == 0
            || !matches!(mode & 0o170_000, 0 | 0o100_000)
            || (mode & 0o111 != 0) != matches!(member, Member::Executable)
        {
            return Err(invalid());
        }
        let size = entry.size();
        let limit = match member {
            Member::Executable => continue,
            Member::Info(..) => MAX_COMMANDER_INFO_PLIST_BYTES,
            Member::LaunchAgent(_) => RemoteControlLaunchAgent::MAX_BYTES,
        };
        if size > limit {
            return Err(invalid());
        }
        let mut xml = String::new();
        entry
            .take(size + 1)
            .read_to_string(&mut xml)
            .map_err(|_| invalid())?;
        if xml.len() as u64 != size {
            return Err(invalid());
        }
        let (id, exe) = match member {
            Member::LaunchAgent(role) if role.accepts(xml.as_bytes()) => continue,
            Member::Info(id, exe) => (id, exe),
            _ => return Err(invalid()),
        };
        let plist = parse_top_level_plist_values(&xml)?;
        for (key, want) in [
            ("CFBundleIdentifier", id),
            ("CFBundleExecutable", exe),
            ("CFBundlePackageType", "APPL"),
            ("CFBundleShortVersionString", version),
        ] {
            if plist.strings.get(key).map(String::as_str) != Some(want) {
                return Err(SignError::PolicyViolation(format!(
                    "Remote Control {key} mismatch"
                )));
            }
        }
        let stamp = bundle.source_commit_plist_key();
        if plist.present_keys.contains(stamp)
            && plist.strings.get(stamp).map(String::as_str) != Some(commit)
        {
            return Err(invalid());
        }
    }
    if !files.is_empty() {
        return Err(invalid());
    }
    Ok(())
}

fn verify_orbit_unsigned_zip(
    zip_bytes: &[u8],
    expected_version: &str,
    expected_commit: &str,
) -> Result<(), SignError> {
    let mut inner = zip::ZipArchive::new(std::io::Cursor::new(zip_bytes)).map_err(|err| {
        SignError::ArchiveInvalid(format!("Orbit inner archive is not a valid ZIP: {err}"))
    })?;
    if inner.is_empty() || inner.len() > MAX_ARCHIVE_ENTRIES {
        return Err(SignError::ArchiveInvalid(format!(
            "Orbit inner ZIP entry count {} must be within 1..={MAX_ARCHIVE_ENTRIES}",
            inner.len()
        )));
    }

    let policy = ReleaseTarget::OrbitApp.policy();
    let app_prefix = format!("{}/", policy.bundle_name());
    let macos_prefix = format!("{app_prefix}Contents/MacOS/");
    let helpers_prefix = format!("{app_prefix}Contents/Helpers/");
    let info_plist_path = format!("{app_prefix}Contents/Info.plist");
    let icon_path = format!("{app_prefix}{}", policy.bundle.icon_relative_path());

    let mut seen_names = HashSet::with_capacity(inner.len());
    let mut macos_entries = BTreeSet::new();
    let mut info_plist_bytes: Option<Vec<u8>> = None;
    let mut icon_present = false;

    for index in 0..inner.len() {
        let mut entry = inner.by_index(index).map_err(|err| {
            SignError::ArchiveInvalid(format!("read Orbit inner ZIP entry {index}: {err}"))
        })?;
        let name = entry
            .name()
            .map_err(|err| {
                SignError::ArchiveInvalid(format!(
                    "invalid Orbit inner ZIP entry name at {index}: {err}"
                ))
            })?
            .into_owned();
        if name.is_empty()
            || name.starts_with('/')
            || name.contains('\\')
            || name.as_bytes().contains(&0)
            || name.split('/').any(|seg| seg == "..")
        {
            return Err(SignError::ArchiveInvalid(format!(
                "unsafe path {name:?} in Orbit unsigned ZIP"
            )));
        }
        let folded_name = name.trim_end_matches('/').to_ascii_lowercase();
        if !seen_names.insert(folded_name) {
            return Err(SignError::ArchiveInvalid(format!(
                "duplicate or case-colliding entry {name:?} in Orbit unsigned ZIP"
            )));
        }
        if entry.is_symlink() {
            return Err(SignError::ArchiveInvalid(format!(
                "symlink entry {name:?} refused in Orbit unsigned ZIP"
            )));
        }
        if let Some(mode) = entry.unix_mode() {
            let kind = mode & 0o170_000;
            if kind != 0 && kind != 0o100_000 && kind != 0o040_000 {
                return Err(SignError::ArchiveInvalid(format!(
                    "non-regular entry {name:?} (mode {mode:#o}) in Orbit unsigned ZIP"
                )));
            }
        }
        if name.contains("_CodeSignature") {
            return Err(SignError::PolicyViolation(format!(
                "unsigned Orbit ZIP unexpectedly contains code signature metadata {name:?}"
            )));
        }
        if name
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .is_some_and(|leaf| leaf.starts_with("._"))
        {
            return Err(SignError::ArchiveInvalid(format!(
                "AppleDouble entry {name:?} refused in Orbit unsigned ZIP"
            )));
        }
        if name != policy.bundle_name() && !name.starts_with(&app_prefix) {
            return Err(SignError::ArchiveInvalid(format!(
                "unexpected top-level entry {name:?} outside {app_prefix:?} in Orbit unsigned ZIP"
            )));
        }
        if name.starts_with(&helpers_prefix) && name != helpers_prefix {
            return Err(SignError::PolicyViolation(
                "unexpected nested helper in helper-free app".into(),
            ));
        }
        if entry.is_dir() {
            continue;
        }

        if let Some(rel) = name.strip_prefix(&macos_prefix) {
            if rel.is_empty() || rel.contains('/') {
                return Err(SignError::PolicyViolation(format!(
                    "unexpected nested path {name:?} under Contents/MacOS/"
                )));
            }
            macos_entries.insert(rel.to_owned());
        } else if name == info_plist_path {
            let declared = entry.size();
            if declared == 0 || declared > MAX_COMMANDER_INFO_PLIST_BYTES {
                return Err(SignError::ArchiveInvalid(format!(
                    "Orbit Info.plist size {declared} must be within 1..={MAX_COMMANDER_INFO_PLIST_BYTES}"
                )));
            }
            let mut raw = Vec::with_capacity(usize::try_from(declared).unwrap_or(0));
            (&mut entry)
                .take(MAX_COMMANDER_INFO_PLIST_BYTES.saturating_add(1))
                .read_to_end(&mut raw)
                .map_err(|err| {
                    SignError::ArchiveInvalid(format!("read Orbit Info.plist: {err}"))
                })?;
            if raw.len() as u64 != declared {
                return Err(SignError::ArchiveInvalid(
                    "Orbit Info.plist extracted length disagreed with ZIP header".into(),
                ));
            }
            info_plist_bytes = Some(raw);
        } else if name == icon_path {
            let declared = entry.size();
            if declared == 0 || declared > MAX_ARCHIVE_BYTES {
                return Err(SignError::PolicyViolation(format!(
                    "Orbit app icon {icon_path:?} size {declared} must be non-empty and within bounds"
                )));
            }
            let mut probe = [0u8; 4];
            let read = entry.read(&mut probe).map_err(|err| {
                SignError::ArchiveInvalid(format!("read Orbit app icon {icon_path:?}: {err}"))
            })?;
            if read == 0 {
                return Err(SignError::ArchiveInvalid(format!(
                    "Orbit app icon {icon_path:?} extracted empty despite header size {declared}"
                )));
            }
            icon_present = true;
        }
    }

    if !icon_present {
        return Err(SignError::PolicyViolation(format!(
            "Orbit unsigned ZIP is missing required app icon {icon_path}"
        )));
    }

    let Some(plist_raw) = info_plist_bytes else {
        return Err(SignError::ArchiveInvalid(format!(
            "Orbit unsigned ZIP is missing {info_plist_path}"
        )));
    };
    let plist_xml = std::str::from_utf8(&plist_raw).map_err(|_| {
        SignError::PolicyViolation("Orbit Info.plist is not valid UTF-8 XML".into())
    })?;
    let plist = parse_top_level_plist_values(plist_xml)?;

    let require_str = |key: &str, want: &str| -> Result<(), SignError> {
        match plist.strings.get(key).map(String::as_str) {
            Some(actual) if actual == want => Ok(()),
            Some(actual) => Err(SignError::PolicyViolation(format!(
                "Orbit Info.plist {key} ({actual:?}) does not match expected {want:?}"
            ))),
            None => Err(SignError::PolicyViolation(format!(
                "Orbit Info.plist is missing required string key {key}"
            ))),
        }
    };
    verify_helper_free_identity(policy.bundle, &plist, &macos_entries)?;
    require_str("CFBundlePackageType", "APPL")?;
    require_str("CFBundleShortVersionString", expected_version)?;
    require_str(policy.bundle.source_commit_plist_key(), expected_commit)?;
    match plist.strings.get("CFBundleIconFile").map(String::as_str) {
        Some(actual) if policy.bundle.matches_icon_plist_value(actual) => {}
        Some(actual) => {
            return Err(SignError::PolicyViolation(format!(
                "Orbit Info.plist CFBundleIconFile ({actual:?}) does not match expected {:?}",
                policy.bundle.icon_name()
            )));
        }
        None => {
            return Err(SignError::PolicyViolation(
                "Orbit Info.plist is missing required string key CFBundleIconFile".into(),
            ));
        }
    }

    for key in &plist.present_keys {
        let lower = key.to_ascii_lowercase();
        if key != policy.bundle.source_commit_plist_key()
            && (lower.starts_with("orbit")
                || lower.contains("cef")
                || lower.contains("chromium")
                || lower.contains("bootstrap"))
        {
            return Err(SignError::PolicyViolation(format!(
                "Orbit Info.plist contains disallowed key {key:?}"
            )));
        }
    }

    Ok(())
}

fn extract_annotator_outer_zip(
    candidate: &VerifiedCiSigningInput,
    archive: &mut zip::ZipArchive<File>,
) -> Result<BoundSigningInput, SignError> {
    let max_zip = candidate.product.contract().max_inner_payload_bytes;
    let entries = read_checked_flat_zip_entries(archive, 2, |name| {
        if name.starts_with("annotator-") && name.ends_with("-macos-arm64-unsigned.zip") {
            Ok(max_zip)
        } else if name.starts_with("annotator-")
            && name.ends_with("-macos-arm64-unsigned.zip.sha256")
        {
            Ok(MAX_SIDECAR_SHA256_BYTES)
        } else {
            Err(SignError::ArchiveInvalid(format!(
                "unexpected file {name:?} in verified Annotator signing artifact"
            )))
        }
    })?;

    let mut zip_entry = None;
    let mut sha_entry = None;
    for (name, bytes) in entries {
        if name.ends_with(".zip.sha256") {
            sha_entry = Some((name, bytes));
        } else if name.ends_with(".zip") {
            zip_entry = Some((name, bytes));
        }
    }
    let (Some((zip_name, zip_bytes)), Some((sha_name, sha_bytes))) = (zip_entry, sha_entry) else {
        return Err(SignError::ArchiveInvalid(
            "verified Annotator signing artifact must contain exactly one unsigned ZIP and one .sha256 sidecar".into(),
        ));
    };

    let expected_sha_name = format!("{zip_name}.sha256");
    if sha_name != expected_sha_name {
        return Err(SignError::ArchiveInvalid(format!(
            "Annotator checksum sidecar {sha_name:?} does not match unsigned ZIP {zip_name:?}"
        )));
    }

    let version = zip_name
        .strip_prefix("annotator-")
        .and_then(|rest| rest.strip_suffix("-macos-arm64-unsigned.zip"))
        .ok_or_else(|| {
            SignError::ArchiveInvalid(format!("unexpected Annotator ZIP name {zip_name:?}"))
        })?
        .to_owned();
    if !is_valid_release_version(&version) {
        return Err(SignError::ValidationFailed(format!(
            "invalid Annotator release version {version:?} in {zip_name:?}"
        )));
    }
    if !zip_bytes.starts_with(&ZIP_LOCAL_HEADER_MAGIC) {
        return Err(SignError::ArchiveInvalid(
            "extracted Annotator unsigned archive is missing PK local ZIP header".into(),
        ));
    }

    let actual_bytes = zip_bytes.len() as u64;
    let actual_sha_hex = HEXLOWER.encode(&Sha256::digest(&zip_bytes));
    let actual_sha = Sha256Hex::parse(&actual_sha_hex)
        .ok_or_else(|| SignError::Internal("computed Annotator SHA-256 invalid".into()))?;

    let sha_text = std::str::from_utf8(&sha_bytes).map_err(|_| {
        SignError::ArchiveInvalid("Annotator .sha256 sidecar is not valid UTF-8".into())
    })?;
    let expected_sidecar_line = format!("{actual_sha_hex}  {zip_name}");
    if !constant_time_eq(
        sha_text.trim_end_matches(['\r', '\n']).as_bytes(),
        expected_sidecar_line.as_bytes(),
    ) {
        return Err(SignError::PolicyViolation(
            "Annotator .sha256 sidecar digest or filename does not match extracted unsigned ZIP"
                .into(),
        ));
    }

    verify_annotator_unsigned_zip(&zip_bytes, &version, &candidate.source_commit)?;

    let release = ApprovedRelease::new(
        ReleaseTarget::Annotator,
        ANNOTATOR_REPOSITORY,
        version,
        candidate.source_commit.clone(),
        actual_sha.clone(),
    )?;

    Ok(BoundSigningInput {
        artifact: ApprovedArtifact::App(release),
        input_sha256: actual_sha,
        input_bytes: actual_bytes,
        payload_bytes: zip_bytes,
    })
}

fn verify_annotator_unsigned_zip(
    zip_bytes: &[u8],
    expected_version: &str,
    expected_commit: &str,
) -> Result<(), SignError> {
    let mut inner = zip::ZipArchive::new(std::io::Cursor::new(zip_bytes)).map_err(|err| {
        SignError::ArchiveInvalid(format!("Annotator inner archive is not a valid ZIP: {err}"))
    })?;
    if inner.is_empty() || inner.len() > MAX_ARCHIVE_ENTRIES {
        return Err(SignError::ArchiveInvalid(format!(
            "Annotator inner ZIP entry count {} must be within 1..={MAX_ARCHIVE_ENTRIES}",
            inner.len()
        )));
    }

    let policy = ReleaseTarget::Annotator.policy();
    let app_prefix = format!("{}/", policy.bundle_name());
    let macos_prefix = format!("{app_prefix}Contents/MacOS/");
    let info_plist_path = format!("{app_prefix}Contents/Info.plist");
    let icon_path = format!("{app_prefix}{}", policy.bundle.icon_relative_path());
    let core_helper_path = format!(
        "{app_prefix}{}",
        ApprovedHelper::AnnotatorCore.relative_path()
    );
    let native_prefix = format!("{app_prefix}{ANNOTATOR_NATIVE_BUNDLE_PATH}/");
    let native_macos_prefix = format!("{native_prefix}Contents/MacOS/");
    let native_info_plist_path = format!("{native_prefix}Contents/Info.plist");

    let mut seen_names = HashSet::with_capacity(inner.len());
    let mut macos_entries = BTreeSet::new();
    let mut native_macos_entries = BTreeSet::new();
    let mut info_plist_bytes: Option<Vec<u8>> = None;
    let mut native_info_plist_bytes: Option<Vec<u8>> = None;
    let mut icon_present = false;
    let mut core_helper_present = false;

    for index in 0..inner.len() {
        let mut entry = inner.by_index(index).map_err(|err| {
            SignError::ArchiveInvalid(format!("read Annotator inner ZIP entry {index}: {err}"))
        })?;
        let name = entry
            .name()
            .map_err(|err| {
                SignError::ArchiveInvalid(format!(
                    "invalid Annotator inner ZIP entry name at {index}: {err}"
                ))
            })?
            .into_owned();
        if name.is_empty()
            || name.starts_with('/')
            || name.contains('\\')
            || name.as_bytes().contains(&0)
            || name.split('/').any(|seg| seg == "..")
        {
            return Err(SignError::ArchiveInvalid(format!(
                "unsafe path {name:?} in Annotator unsigned ZIP"
            )));
        }
        let folded_name = name.trim_end_matches('/').to_ascii_lowercase();
        if !seen_names.insert(folded_name) {
            return Err(SignError::ArchiveInvalid(format!(
                "duplicate or case-colliding entry {name:?} in Annotator unsigned ZIP"
            )));
        }
        if entry.is_symlink() {
            return Err(SignError::ArchiveInvalid(format!(
                "symlink entry {name:?} refused in Annotator unsigned ZIP"
            )));
        }
        if let Some(mode) = entry.unix_mode() {
            let kind = mode & 0o170_000;
            if kind != 0 && kind != 0o100_000 && kind != 0o040_000 {
                return Err(SignError::ArchiveInvalid(format!(
                    "non-regular entry {name:?} (mode {mode:#o}) in Annotator unsigned ZIP"
                )));
            }
        }
        if name.contains("_CodeSignature") {
            return Err(SignError::PolicyViolation(format!(
                "unsigned Annotator ZIP unexpectedly contains code signature metadata {name:?}"
            )));
        }
        if name
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .is_some_and(|leaf| leaf.starts_with("._"))
        {
            return Err(SignError::ArchiveInvalid(format!(
                "AppleDouble entry {name:?} refused in Annotator unsigned ZIP"
            )));
        }
        if name != policy.bundle_name() && !name.starts_with(&app_prefix) {
            return Err(SignError::ArchiveInvalid(format!(
                "unexpected top-level entry {name:?} outside {app_prefix:?} in Annotator unsigned ZIP"
            )));
        }
        if entry.is_dir() {
            continue;
        }

        if let Some(rel) = name.strip_prefix(&macos_prefix) {
            if rel.is_empty() || rel.contains('/') {
                return Err(SignError::PolicyViolation(format!(
                    "unexpected nested path {name:?} under Contents/MacOS/"
                )));
            }
            macos_entries.insert(rel.to_owned());
        } else if let Some(rel) = name.strip_prefix(&native_macos_prefix) {
            if rel.is_empty() || rel.contains('/') {
                return Err(SignError::PolicyViolation(format!(
                    "unexpected nested path {name:?} under {ANNOTATOR_NATIVE_BUNDLE_PATH}/Contents/MacOS/"
                )));
            }
            native_macos_entries.insert(rel.to_owned());
        } else if name == info_plist_path {
            let declared = entry.size();
            if declared == 0 || declared > MAX_COMMANDER_INFO_PLIST_BYTES {
                return Err(SignError::ArchiveInvalid(format!(
                    "Annotator Info.plist size {declared} must be within 1..={MAX_COMMANDER_INFO_PLIST_BYTES}"
                )));
            }
            let mut raw = Vec::with_capacity(usize::try_from(declared).unwrap_or(0));
            (&mut entry)
                .take(MAX_COMMANDER_INFO_PLIST_BYTES.saturating_add(1))
                .read_to_end(&mut raw)
                .map_err(|err| {
                    SignError::ArchiveInvalid(format!("read Annotator Info.plist: {err}"))
                })?;
            if raw.len() as u64 != declared {
                return Err(SignError::ArchiveInvalid(
                    "Annotator Info.plist extracted length disagreed with ZIP header".into(),
                ));
            }
            info_plist_bytes = Some(raw);
        } else if name == native_info_plist_path {
            let declared = entry.size();
            if declared == 0 || declared > MAX_COMMANDER_CEF_HOST_INFO_PLIST_BYTES {
                return Err(SignError::ArchiveInvalid(format!(
                    "AnnotatorNative Info.plist size {declared} must be within 1..={MAX_COMMANDER_CEF_HOST_INFO_PLIST_BYTES}"
                )));
            }
            let mut raw = Vec::with_capacity(usize::try_from(declared).unwrap_or(0));
            (&mut entry)
                .take(MAX_COMMANDER_CEF_HOST_INFO_PLIST_BYTES.saturating_add(1))
                .read_to_end(&mut raw)
                .map_err(|err| {
                    SignError::ArchiveInvalid(format!("read AnnotatorNative Info.plist: {err}"))
                })?;
            if raw.len() as u64 != declared {
                return Err(SignError::ArchiveInvalid(
                    "AnnotatorNative Info.plist extracted length disagreed with ZIP header".into(),
                ));
            }
            native_info_plist_bytes = Some(raw);
        } else if name == icon_path {
            let declared = entry.size();
            if declared == 0 || declared > MAX_ARCHIVE_BYTES {
                return Err(SignError::PolicyViolation(format!(
                    "Annotator app icon {icon_path:?} size {declared} must be non-empty and within bounds"
                )));
            }
            let mut probe = [0u8; 4];
            let read = entry.read(&mut probe).map_err(|err| {
                SignError::ArchiveInvalid(format!("read Annotator app icon {icon_path:?}: {err}"))
            })?;
            if read == 0 {
                return Err(SignError::ArchiveInvalid(format!(
                    "Annotator app icon {icon_path:?} extracted empty despite header size {declared}"
                )));
            }
            icon_present = true;
        } else if name == core_helper_path {
            let declared = entry.size();
            if declared == 0 || declared > MAX_ARCHIVE_BYTES {
                return Err(SignError::PolicyViolation(format!(
                    "Annotator core helper {core_helper_path:?} size {declared} must be non-empty and within bounds"
                )));
            }
            let mut probe = [0u8; 4];
            let read = entry.read(&mut probe).map_err(|err| {
                SignError::ArchiveInvalid(format!(
                    "read Annotator core helper {core_helper_path:?}: {err}"
                ))
            })?;
            if read == 0 {
                return Err(SignError::ArchiveInvalid(format!(
                    "Annotator core helper {core_helper_path:?} extracted empty despite header size {declared}"
                )));
            }
            core_helper_present = true;
        }
    }

    if !icon_present {
        return Err(SignError::PolicyViolation(format!(
            "Annotator unsigned ZIP is missing required app icon {icon_path}"
        )));
    }
    if !core_helper_present {
        return Err(SignError::PolicyViolation(format!(
            "Annotator unsigned ZIP is missing required helper {core_helper_path}"
        )));
    }

    let expected_macos: BTreeSet<String> = [policy.bundle.executable_name().to_owned()].into();
    if macos_entries != expected_macos {
        return Err(SignError::PolicyViolation(format!(
            "Annotator Contents/MacOS entries {macos_entries:?} did not match exact approved set {expected_macos:?}"
        )));
    }
    let expected_native_macos: BTreeSet<String> = ["annotator-native".to_owned()].into();
    if native_macos_entries != expected_native_macos {
        return Err(SignError::PolicyViolation(format!(
            "AnnotatorNative Contents/MacOS entries {native_macos_entries:?} did not match exact approved set {expected_native_macos:?}"
        )));
    }

    let Some(plist_raw) = info_plist_bytes else {
        return Err(SignError::ArchiveInvalid(format!(
            "Annotator unsigned ZIP is missing {info_plist_path}"
        )));
    };
    let plist_xml = std::str::from_utf8(&plist_raw).map_err(|_| {
        SignError::PolicyViolation("Annotator Info.plist is not valid UTF-8 XML".into())
    })?;
    let plist = parse_top_level_plist_values(plist_xml)?;

    let require_str = |key: &str, want: &str| -> Result<(), SignError> {
        match plist.strings.get(key).map(String::as_str) {
            Some(actual) if actual == want => Ok(()),
            Some(actual) => Err(SignError::PolicyViolation(format!(
                "Annotator Info.plist {key} ({actual:?}) does not match expected {want:?}"
            ))),
            None => Err(SignError::PolicyViolation(format!(
                "Annotator Info.plist is missing required string key {key}"
            ))),
        }
    };
    require_str("CFBundleIdentifier", policy.bundle_id())?;
    require_str("CFBundleExecutable", policy.bundle.executable_name())?;
    require_str("CFBundleName", "Annotator")?;
    require_str("CFBundleDisplayName", "Annotator")?;
    require_str("CFBundlePackageType", "APPL")?;
    require_str("CFBundleShortVersionString", expected_version)?;
    require_str(policy.bundle.source_commit_plist_key(), expected_commit)?;
    match plist.strings.get("CFBundleIconFile").map(String::as_str) {
        Some(actual) if policy.bundle.matches_icon_plist_value(actual) => {}
        Some(actual) => {
            return Err(SignError::PolicyViolation(format!(
                "Annotator Info.plist CFBundleIconFile ({actual:?}) does not match expected {:?}",
                policy.bundle.icon_name()
            )));
        }
        None => {
            return Err(SignError::PolicyViolation(
                "Annotator Info.plist is missing required string key CFBundleIconFile".into(),
            ));
        }
    }
    for key in &plist.present_keys {
        let lower = key.to_ascii_lowercase();
        if key != policy.bundle.source_commit_plist_key()
            && (lower.starts_with("orbit")
                || lower.starts_with("annotator")
                || lower.contains("cef")
                || lower.contains("chromium")
                || lower.contains("bootstrap"))
        {
            return Err(SignError::PolicyViolation(format!(
                "Annotator Info.plist contains disallowed key {key:?}"
            )));
        }
    }

    let Some(native_plist_raw) = native_info_plist_bytes else {
        return Err(SignError::ArchiveInvalid(format!(
            "Annotator unsigned ZIP is missing {native_info_plist_path}"
        )));
    };
    let native_plist_xml = std::str::from_utf8(&native_plist_raw).map_err(|_| {
        SignError::PolicyViolation("AnnotatorNative Info.plist is not valid UTF-8 XML".into())
    })?;
    let native_plist = parse_top_level_plist_values(native_plist_xml)?;
    for (key, want) in [
        (
            "CFBundleIdentifier",
            ApprovedHelper::AnnotatorNative.identifier(),
        ),
        ("CFBundleExecutable", "annotator-native"),
        ("CFBundlePackageType", "APPL"),
    ] {
        match native_plist.strings.get(key).map(String::as_str) {
            Some(actual) if actual == want => {}
            Some(actual) => {
                return Err(SignError::PolicyViolation(format!(
                    "AnnotatorNative Info.plist {key} ({actual:?}) does not match expected {want:?}"
                )));
            }
            None => {
                return Err(SignError::PolicyViolation(format!(
                    "AnnotatorNative Info.plist is missing required string key {key}"
                )));
            }
        }
    }

    Ok(())
}

fn extract_operator_outer_zip(
    candidate: &VerifiedCiSigningInput,
    archive: &mut zip::ZipArchive<File>,
) -> Result<BoundSigningInput, SignError> {
    let max_zip = candidate.product.contract().max_inner_payload_bytes;
    let entries = read_checked_flat_zip_entries(archive, 2, |name| {
        if name.starts_with("operator-") && name.ends_with("-macos-arm64-unsigned.zip") {
            Ok(max_zip)
        } else if name.starts_with("operator-")
            && name.ends_with("-macos-arm64-unsigned.zip.sha256")
        {
            Ok(MAX_SIDECAR_SHA256_BYTES)
        } else {
            Err(SignError::ArchiveInvalid(format!(
                "unexpected file {name:?} in verified Operator signing artifact"
            )))
        }
    })?;

    let mut zip_entry = None;
    let mut sha_entry = None;
    for (name, bytes) in entries {
        if name.ends_with(".zip.sha256") {
            sha_entry = Some((name, bytes));
        } else if name.ends_with(".zip") {
            zip_entry = Some((name, bytes));
        }
    }
    let (Some((zip_name, zip_bytes)), Some((sha_name, sha_bytes))) = (zip_entry, sha_entry) else {
        return Err(SignError::ArchiveInvalid(
            "verified Operator signing artifact must contain exactly one unsigned ZIP and one .sha256 sidecar".into(),
        ));
    };

    let expected_sha_name = format!("{zip_name}.sha256");
    if sha_name != expected_sha_name {
        return Err(SignError::ArchiveInvalid(format!(
            "Operator checksum sidecar {sha_name:?} does not match unsigned ZIP {zip_name:?}"
        )));
    }

    let version = zip_name
        .strip_prefix("operator-")
        .and_then(|rest| rest.strip_suffix("-macos-arm64-unsigned.zip"))
        .ok_or_else(|| {
            SignError::ArchiveInvalid(format!("unexpected Operator ZIP name {zip_name:?}"))
        })?
        .to_owned();
    if !is_valid_release_version(&version) {
        return Err(SignError::ValidationFailed(format!(
            "invalid Operator release version {version:?} in {zip_name:?}"
        )));
    }
    if !zip_bytes.starts_with(&ZIP_LOCAL_HEADER_MAGIC) {
        return Err(SignError::ArchiveInvalid(
            "extracted Operator unsigned archive is missing PK local ZIP header".into(),
        ));
    }

    let actual_bytes = zip_bytes.len() as u64;
    let actual_sha_hex = HEXLOWER.encode(&Sha256::digest(&zip_bytes));
    let actual_sha = Sha256Hex::parse(&actual_sha_hex)
        .ok_or_else(|| SignError::Internal("computed Operator SHA-256 invalid".into()))?;

    let sha_text = std::str::from_utf8(&sha_bytes).map_err(|_| {
        SignError::ArchiveInvalid("Operator .sha256 sidecar is not valid UTF-8".into())
    })?;
    let expected_sidecar_line = format!("{actual_sha_hex}  {zip_name}");
    if !constant_time_eq(
        sha_text.trim_end_matches(['\r', '\n']).as_bytes(),
        expected_sidecar_line.as_bytes(),
    ) {
        return Err(SignError::PolicyViolation(
            "Operator .sha256 sidecar digest or filename does not match extracted unsigned ZIP"
                .into(),
        ));
    }

    verify_operator_unsigned_zip(&zip_bytes, &version, &candidate.source_commit)?;

    let release = ApprovedRelease::new(
        ReleaseTarget::Operator,
        OPERATOR_REPOSITORY,
        version,
        candidate.source_commit.clone(),
        actual_sha.clone(),
    )?;

    Ok(BoundSigningInput {
        artifact: ApprovedArtifact::App(release),
        input_sha256: actual_sha,
        input_bytes: actual_bytes,
        payload_bytes: zip_bytes,
    })
}

fn validate_operator_helper_symlink(
    app_prefix: &str,
    entry_name: &str,
    target: &str,
) -> Option<String> {
    let rel = entry_name.strip_prefix(app_prefix)?;
    for nested in [OPERATOR_NATIVE_BUNDLE_PATH, OPERATOR_STT_BUNDLE_PATH] {
        let Some(after_nested) = rel.strip_prefix(nested) else {
            continue;
        };
        let Some(name) = after_nested.strip_prefix("/Contents/MacOS/") else {
            continue;
        };
        if name.is_empty()
            || name == "."
            || name == ".."
            || name.contains('/')
            || name.contains('\\')
            || name.starts_with("._")
            || name == ".DS_Store"
            || name.bytes().any(|b| b <= 0x1f || b == 0x7f)
        {
            return None;
        }
        if target == format!("../Resources/{name}") {
            return Some(format!("{app_prefix}{nested}/Contents/Resources/{name}"));
        }
        return None;
    }
    None
}

fn verify_operator_unsigned_zip(
    zip_bytes: &[u8],
    expected_version: &str,
    expected_commit: &str,
) -> Result<(), SignError> {
    let mut inner = zip::ZipArchive::new(std::io::Cursor::new(zip_bytes)).map_err(|err| {
        SignError::ArchiveInvalid(format!("Operator inner archive is not a valid ZIP: {err}"))
    })?;
    if inner.is_empty() || inner.len() > MAX_ARCHIVE_ENTRIES {
        return Err(SignError::ArchiveInvalid(format!(
            "Operator inner ZIP entry count {} must be within 1..={MAX_ARCHIVE_ENTRIES}",
            inner.len()
        )));
    }

    let policy = ReleaseTarget::Operator.policy();
    let app_prefix = format!("{}/", policy.bundle_name());
    let macos_prefix = format!("{app_prefix}Contents/MacOS/");
    let info_plist_path = format!("{app_prefix}Contents/Info.plist");
    let icon_path = format!("{app_prefix}{}", policy.bundle.icon_relative_path());
    let native_prefix = format!("{app_prefix}{OPERATOR_NATIVE_BUNDLE_PATH}/");
    let native_macos_prefix = format!("{native_prefix}Contents/MacOS/");
    let native_info_plist_path = format!("{native_prefix}Contents/Info.plist");
    let stt_prefix = format!("{app_prefix}{OPERATOR_STT_BUNDLE_PATH}/");
    let stt_macos_prefix = format!("{stt_prefix}Contents/MacOS/");
    let stt_info_plist_path = format!("{stt_prefix}Contents/Info.plist");

    let mut seen_names = HashSet::with_capacity(inner.len());
    let mut regular_or_dir_paths = HashSet::with_capacity(inner.len());
    let mut symlink_resolved_targets: Vec<(String, String)> = Vec::new();
    let mut macos_entries = BTreeSet::new();
    let mut native_macos_entries = BTreeSet::new();
    let mut stt_macos_entries = BTreeSet::new();
    let mut info_plist_bytes: Option<Vec<u8>> = None;
    let mut native_info_plist_bytes: Option<Vec<u8>> = None;
    let mut stt_info_plist_bytes: Option<Vec<u8>> = None;
    let mut icon_present = false;

    for index in 0..inner.len() {
        let mut entry = inner.by_index(index).map_err(|err| {
            SignError::ArchiveInvalid(format!("read Operator inner ZIP entry {index}: {err}"))
        })?;
        let name = entry
            .name()
            .map_err(|err| {
                SignError::ArchiveInvalid(format!(
                    "invalid Operator inner ZIP entry name at {index}: {err}"
                ))
            })?
            .into_owned();
        if name.is_empty()
            || name.starts_with('/')
            || name.contains('\\')
            || name.as_bytes().contains(&0)
            || name.split('/').any(|seg| seg == "..")
        {
            return Err(SignError::ArchiveInvalid(format!(
                "unsafe path {name:?} in Operator unsigned ZIP"
            )));
        }
        let folded_name = name.trim_end_matches('/').to_ascii_lowercase();
        if !seen_names.insert(folded_name) {
            return Err(SignError::ArchiveInvalid(format!(
                "duplicate or case-colliding entry {name:?} in Operator unsigned ZIP"
            )));
        }
        if name.contains("_CodeSignature") {
            return Err(SignError::PolicyViolation(format!(
                "unsigned Operator ZIP unexpectedly contains code signature metadata {name:?}"
            )));
        }
        if name
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .is_some_and(|leaf| leaf.starts_with("._"))
        {
            return Err(SignError::ArchiveInvalid(format!(
                "AppleDouble entry {name:?} refused in Operator unsigned ZIP"
            )));
        }
        if name != policy.bundle_name() && !name.starts_with(&app_prefix) {
            return Err(SignError::ArchiveInvalid(format!(
                "unexpected top-level entry {name:?} outside {app_prefix:?} in Operator unsigned ZIP"
            )));
        }

        if entry.is_symlink() {
            let declared = entry.size();
            if declared == 0 || declared > MAX_OPERATOR_SYMLINK_TARGET_BYTES {
                return Err(SignError::ArchiveInvalid(format!(
                    "Operator symlink entry {name:?} target length {declared} is out of bounds"
                )));
            }
            let mut target_bytes = Vec::with_capacity(usize::try_from(declared).unwrap_or(0));
            (&mut entry)
                .take(MAX_OPERATOR_SYMLINK_TARGET_BYTES.saturating_add(1))
                .read_to_end(&mut target_bytes)
                .map_err(|err| {
                    SignError::ArchiveInvalid(format!(
                        "read Operator symlink target {name:?}: {err}"
                    ))
                })?;
            if target_bytes.len() as u64 != declared {
                return Err(SignError::ArchiveInvalid(format!(
                    "Operator symlink {name:?} target length disagreed with ZIP header"
                )));
            }
            let target = String::from_utf8(target_bytes).map_err(|_| {
                SignError::ArchiveInvalid(format!(
                    "Operator symlink {name:?} target is not valid UTF-8"
                ))
            })?;
            let Some(resolved) = validate_operator_helper_symlink(&app_prefix, &name, &target)
            else {
                return Err(SignError::ArchiveInvalid(format!(
                    "symlink entry {name:?} -> {target:?} refused in Operator unsigned ZIP"
                )));
            };
            symlink_resolved_targets.push((name, resolved));
            continue;
        }

        if let Some(mode) = entry.unix_mode() {
            let kind = mode & 0o170_000;
            if kind != 0 && kind != 0o100_000 && kind != 0o040_000 {
                return Err(SignError::ArchiveInvalid(format!(
                    "non-regular entry {name:?} (mode {mode:#o}) in Operator unsigned ZIP"
                )));
            }
        }

        // Record non-symlink paths (and their implicit parent directories) so helper symlinks can
        // be verified against real existing targets under that helper's `Contents/Resources/`.
        let trimmed = name.trim_end_matches('/');
        regular_or_dir_paths.insert(trimmed.to_owned());
        let mut cur = trimmed;
        while let Some((parent, _)) = cur.rsplit_once('/') {
            if !regular_or_dir_paths.insert(parent.to_owned()) {
                break;
            }
            cur = parent;
        }

        if entry.is_dir() {
            continue;
        }

        if let Some(rel) = name.strip_prefix(&macos_prefix) {
            if rel.is_empty() || rel.contains('/') {
                return Err(SignError::PolicyViolation(format!(
                    "unexpected nested path {name:?} under Contents/MacOS/"
                )));
            }
            macos_entries.insert(rel.to_owned());
        } else if let Some(rel) = name.strip_prefix(&native_macos_prefix) {
            if rel.is_empty() || rel.contains('/') {
                return Err(SignError::PolicyViolation(format!(
                    "unexpected nested path {name:?} under {OPERATOR_NATIVE_BUNDLE_PATH}/Contents/MacOS/"
                )));
            }
            native_macos_entries.insert(rel.to_owned());
        } else if let Some(rel) = name.strip_prefix(&stt_macos_prefix) {
            if rel.is_empty() || rel.contains('/') {
                return Err(SignError::PolicyViolation(format!(
                    "unexpected nested path {name:?} under {OPERATOR_STT_BUNDLE_PATH}/Contents/MacOS/"
                )));
            }
            stt_macos_entries.insert(rel.to_owned());
        } else if name == info_plist_path {
            let declared = entry.size();
            if declared == 0 || declared > MAX_COMMANDER_INFO_PLIST_BYTES {
                return Err(SignError::ArchiveInvalid(format!(
                    "Operator Info.plist size {declared} must be within 1..={MAX_COMMANDER_INFO_PLIST_BYTES}"
                )));
            }
            let mut raw = Vec::with_capacity(usize::try_from(declared).unwrap_or(0));
            (&mut entry)
                .take(MAX_COMMANDER_INFO_PLIST_BYTES.saturating_add(1))
                .read_to_end(&mut raw)
                .map_err(|err| {
                    SignError::ArchiveInvalid(format!("read Operator Info.plist: {err}"))
                })?;
            if raw.len() as u64 != declared {
                return Err(SignError::ArchiveInvalid(
                    "Operator Info.plist extracted length disagreed with ZIP header".into(),
                ));
            }
            info_plist_bytes = Some(raw);
        } else if name == native_info_plist_path {
            let declared = entry.size();
            if declared == 0 || declared > MAX_COMMANDER_CEF_HOST_INFO_PLIST_BYTES {
                return Err(SignError::ArchiveInvalid(format!(
                    "OperatorNative Info.plist size {declared} must be within 1..={MAX_COMMANDER_CEF_HOST_INFO_PLIST_BYTES}"
                )));
            }
            let mut raw = Vec::with_capacity(usize::try_from(declared).unwrap_or(0));
            (&mut entry)
                .take(MAX_COMMANDER_CEF_HOST_INFO_PLIST_BYTES.saturating_add(1))
                .read_to_end(&mut raw)
                .map_err(|err| {
                    SignError::ArchiveInvalid(format!("read OperatorNative Info.plist: {err}"))
                })?;
            if raw.len() as u64 != declared {
                return Err(SignError::ArchiveInvalid(
                    "OperatorNative Info.plist extracted length disagreed with ZIP header".into(),
                ));
            }
            native_info_plist_bytes = Some(raw);
        } else if name == stt_info_plist_path {
            let declared = entry.size();
            if declared == 0 || declared > MAX_COMMANDER_CEF_HOST_INFO_PLIST_BYTES {
                return Err(SignError::ArchiveInvalid(format!(
                    "OperatorSTT Info.plist size {declared} must be within 1..={MAX_COMMANDER_CEF_HOST_INFO_PLIST_BYTES}"
                )));
            }
            let mut raw = Vec::with_capacity(usize::try_from(declared).unwrap_or(0));
            (&mut entry)
                .take(MAX_COMMANDER_CEF_HOST_INFO_PLIST_BYTES.saturating_add(1))
                .read_to_end(&mut raw)
                .map_err(|err| {
                    SignError::ArchiveInvalid(format!("read OperatorSTT Info.plist: {err}"))
                })?;
            if raw.len() as u64 != declared {
                return Err(SignError::ArchiveInvalid(
                    "OperatorSTT Info.plist extracted length disagreed with ZIP header".into(),
                ));
            }
            stt_info_plist_bytes = Some(raw);
        } else if name == icon_path {
            let declared = entry.size();
            if declared == 0 || declared > MAX_ARCHIVE_BYTES {
                return Err(SignError::PolicyViolation(format!(
                    "Operator app icon {icon_path:?} size {declared} must be non-empty and within bounds"
                )));
            }
            let mut probe = [0u8; 4];
            let read = entry.read(&mut probe).map_err(|err| {
                SignError::ArchiveInvalid(format!("read Operator app icon {icon_path:?}: {err}"))
            })?;
            if read == 0 {
                return Err(SignError::ArchiveInvalid(format!(
                    "Operator app icon {icon_path:?} extracted empty despite header size {declared}"
                )));
            }
            icon_present = true;
        }
    }

    for (link_name, resolved_target) in &symlink_resolved_targets {
        if !regular_or_dir_paths.contains(resolved_target) {
            return Err(SignError::PolicyViolation(format!(
                "Operator helper symlink {link_name:?} target {resolved_target:?} does not exist as a regular resource"
            )));
        }
    }

    if !icon_present {
        return Err(SignError::PolicyViolation(format!(
            "Operator unsigned ZIP is missing required app icon {icon_path}"
        )));
    }

    let expected_macos: BTreeSet<String> = [policy.bundle.executable_name().to_owned()].into();
    if macos_entries != expected_macos {
        return Err(SignError::PolicyViolation(format!(
            "Operator Contents/MacOS entries {macos_entries:?} did not match exact approved set {expected_macos:?}"
        )));
    }
    let expected_native_macos: BTreeSet<String> = ["operator-native".to_owned()].into();
    if native_macos_entries != expected_native_macos {
        return Err(SignError::PolicyViolation(format!(
            "OperatorNative Contents/MacOS entries {native_macos_entries:?} did not match exact approved set {expected_native_macos:?}"
        )));
    }
    let expected_stt_macos: BTreeSet<String> = ["operator-stt".to_owned()].into();
    if stt_macos_entries != expected_stt_macos {
        return Err(SignError::PolicyViolation(format!(
            "OperatorSTT Contents/MacOS entries {stt_macos_entries:?} did not match exact approved set {expected_stt_macos:?}"
        )));
    }

    let Some(plist_raw) = info_plist_bytes else {
        return Err(SignError::ArchiveInvalid(format!(
            "Operator unsigned ZIP is missing {info_plist_path}"
        )));
    };
    let plist_xml = std::str::from_utf8(&plist_raw).map_err(|_| {
        SignError::PolicyViolation("Operator Info.plist is not valid UTF-8 XML".into())
    })?;
    let plist = parse_top_level_plist_values(plist_xml)?;

    let require_str = |key: &str, want: &str| -> Result<(), SignError> {
        match plist.strings.get(key).map(String::as_str) {
            Some(actual) if actual == want => Ok(()),
            Some(actual) => Err(SignError::PolicyViolation(format!(
                "Operator Info.plist {key} ({actual:?}) does not match expected {want:?}"
            ))),
            None => Err(SignError::PolicyViolation(format!(
                "Operator Info.plist is missing required string key {key}"
            ))),
        }
    };
    require_str("CFBundleIdentifier", policy.bundle_id())?;
    require_str("CFBundleExecutable", policy.bundle.executable_name())?;
    require_str("CFBundleName", "Operator")?;
    require_str("CFBundleDisplayName", "Operator")?;
    require_str("CFBundlePackageType", "APPL")?;
    require_str("CFBundleShortVersionString", expected_version)?;
    require_str(policy.bundle.source_commit_plist_key(), expected_commit)?;
    match plist.strings.get("CFBundleIconFile").map(String::as_str) {
        Some(actual) if policy.bundle.matches_icon_plist_value(actual) => {}
        Some(actual) => {
            return Err(SignError::PolicyViolation(format!(
                "Operator Info.plist CFBundleIconFile ({actual:?}) does not match expected {:?}",
                policy.bundle.icon_name()
            )));
        }
        None => {
            return Err(SignError::PolicyViolation(
                "Operator Info.plist is missing required string key CFBundleIconFile".into(),
            ));
        }
    }
    for key in &plist.present_keys {
        if key == policy.bundle.source_commit_plist_key()
            || matches!(
                key.as_str(),
                "OperatorBuildDate" | "OperatorDesignKitCommit"
            )
        {
            continue;
        }
        let lower = key.to_ascii_lowercase();
        if lower.starts_with("orbit")
            || lower.starts_with("annotator")
            || lower.starts_with("operator")
            || lower.contains("cef")
            || lower.contains("chromium")
            || lower.contains("bootstrap")
        {
            return Err(SignError::PolicyViolation(format!(
                "Operator Info.plist contains disallowed key {key:?}"
            )));
        }
    }

    for (label, plist_bytes, plist_path, expected_id, expected_exec) in [
        (
            "OperatorNative",
            native_info_plist_bytes,
            native_info_plist_path.as_str(),
            ApprovedHelper::OperatorNative.identifier(),
            "operator-native",
        ),
        (
            "OperatorSTT",
            stt_info_plist_bytes,
            stt_info_plist_path.as_str(),
            ApprovedHelper::OperatorStt.identifier(),
            "operator-stt",
        ),
    ] {
        let Some(raw) = plist_bytes else {
            return Err(SignError::ArchiveInvalid(format!(
                "Operator unsigned ZIP is missing {plist_path}"
            )));
        };
        let xml = std::str::from_utf8(&raw).map_err(|_| {
            SignError::PolicyViolation(format!("{label} Info.plist is not valid UTF-8 XML"))
        })?;
        let parsed = parse_top_level_plist_values(xml)?;
        for (key, want) in [
            ("CFBundleIdentifier", expected_id),
            ("CFBundleExecutable", expected_exec),
            ("CFBundlePackageType", "APPL"),
        ] {
            match parsed.strings.get(key).map(String::as_str) {
                Some(actual) if actual == want => {}
                Some(actual) => {
                    return Err(SignError::PolicyViolation(format!(
                        "{label} Info.plist {key} ({actual:?}) does not match expected {want:?}"
                    )));
                }
                None => {
                    return Err(SignError::PolicyViolation(format!(
                        "{label} Info.plist is missing required string key {key}"
                    )));
                }
            }
        }
    }

    Ok(())
}

fn extract_vault_outer_zip(
    candidate: &VerifiedCiSigningInput,
    archive: &mut zip::ZipArchive<File>,
) -> Result<BoundSigningInput, SignError> {
    let max_zip = candidate.product.contract().max_inner_payload_bytes;
    let entries = read_checked_flat_zip_entries(archive, 2, |name| {
        if name.starts_with("vault-") && name.ends_with("-macos-arm64-unsigned.zip") {
            Ok(max_zip)
        } else if name.starts_with("vault-") && name.ends_with("-macos-arm64-unsigned.zip.sha256") {
            Ok(MAX_SIDECAR_SHA256_BYTES)
        } else {
            Err(SignError::ArchiveInvalid(format!(
                "unexpected file {name:?} in verified Vault signing artifact"
            )))
        }
    })?;

    let mut zip_entry = None;
    let mut sha_entry = None;
    for (name, bytes) in entries {
        if name.ends_with(".zip.sha256") {
            sha_entry = Some((name, bytes));
        } else if name.ends_with(".zip") {
            zip_entry = Some((name, bytes));
        }
    }
    let (Some((zip_name, zip_bytes)), Some((sha_name, sha_bytes))) = (zip_entry, sha_entry) else {
        return Err(SignError::ArchiveInvalid(
            "verified Vault signing artifact must contain exactly one unsigned ZIP and one .sha256 sidecar".into(),
        ));
    };

    let expected_sha_name = format!("{zip_name}.sha256");
    if sha_name != expected_sha_name {
        return Err(SignError::ArchiveInvalid(format!(
            "Vault checksum sidecar {sha_name:?} does not match unsigned ZIP {zip_name:?}"
        )));
    }

    let version = zip_name
        .strip_prefix("vault-")
        .and_then(|rest| rest.strip_suffix("-macos-arm64-unsigned.zip"))
        .ok_or_else(|| {
            SignError::ArchiveInvalid(format!("unexpected Vault ZIP name {zip_name:?}"))
        })?
        .to_owned();
    if !is_valid_release_version(&version) {
        return Err(SignError::ValidationFailed(format!(
            "invalid Vault release version {version:?} in {zip_name:?}"
        )));
    }
    if !zip_bytes.starts_with(&ZIP_LOCAL_HEADER_MAGIC) {
        return Err(SignError::ArchiveInvalid(
            "extracted Vault unsigned archive is missing PK local ZIP header".into(),
        ));
    }

    let actual_bytes = zip_bytes.len() as u64;
    let actual_sha_hex = HEXLOWER.encode(&Sha256::digest(&zip_bytes));
    let actual_sha = Sha256Hex::parse(&actual_sha_hex)
        .ok_or_else(|| SignError::Internal("computed Vault SHA-256 invalid".into()))?;

    let sha_text = std::str::from_utf8(&sha_bytes).map_err(|_| {
        SignError::ArchiveInvalid("Vault .sha256 sidecar is not valid UTF-8".into())
    })?;
    let expected_sidecar_line = format!("{actual_sha_hex}  {zip_name}");
    if !constant_time_eq(
        sha_text.trim_end_matches(['\r', '\n']).as_bytes(),
        expected_sidecar_line.as_bytes(),
    ) {
        return Err(SignError::PolicyViolation(
            "Vault .sha256 sidecar digest or filename does not match extracted unsigned ZIP".into(),
        ));
    }

    verify_vault_unsigned_zip(&zip_bytes, &version, &candidate.source_commit)?;

    let release = ApprovedRelease::new(
        ReleaseTarget::Vault,
        VAULT_REPOSITORY,
        version,
        candidate.source_commit.clone(),
        actual_sha.clone(),
    )?;

    Ok(BoundSigningInput {
        artifact: ApprovedArtifact::App(release),
        input_sha256: actual_sha,
        input_bytes: actual_bytes,
        payload_bytes: zip_bytes,
    })
}

fn verify_vault_unsigned_zip(
    zip_bytes: &[u8],
    expected_version: &str,
    expected_commit: &str,
) -> Result<(), SignError> {
    let mut inner = zip::ZipArchive::new(std::io::Cursor::new(zip_bytes)).map_err(|err| {
        SignError::ArchiveInvalid(format!("Vault inner archive is not a valid ZIP: {err}"))
    })?;
    if inner.is_empty() || inner.len() > MAX_ARCHIVE_ENTRIES {
        return Err(SignError::ArchiveInvalid(format!(
            "Vault inner ZIP entry count {} must be within 1..={MAX_ARCHIVE_ENTRIES}",
            inner.len()
        )));
    }

    let policy = ReleaseTarget::Vault.policy();
    let app_prefix = format!("{}/", policy.bundle_name());
    let macos_prefix = format!("{app_prefix}Contents/MacOS/");
    let frameworks_prefix = format!("{app_prefix}Contents/Frameworks/");
    let helpers_prefix = format!("{app_prefix}Contents/Helpers/");
    let info_plist_path = format!("{app_prefix}Contents/Info.plist");
    let icon_path = format!("{app_prefix}{}", policy.bundle.icon_relative_path());
    let launch_agent_path = format!("{app_prefix}{VAULT_CONNECTED_APPS_LAUNCH_AGENT_PATH}");
    let autofill_prefix = format!("{app_prefix}{VAULT_MAC_AUTOFILL_BUNDLE_PATH}/");
    let autofill_macos_prefix = format!("{autofill_prefix}Contents/MacOS/");
    let autofill_macos_lower =
        format!("{VAULT_MAC_AUTOFILL_BUNDLE_PATH}/contents/macos/").to_ascii_lowercase();
    let autofill_info_plist_path = format!("{autofill_prefix}Contents/Info.plist");
    let safari_prefix = format!("{app_prefix}{VAULT_SAFARI_MAC_BUNDLE_PATH}/");
    let safari_macos_prefix = format!("{safari_prefix}Contents/MacOS/");
    let safari_macos_lower =
        format!("{VAULT_SAFARI_MAC_BUNDLE_PATH}/contents/macos/").to_ascii_lowercase();
    let safari_info_plist_path = format!("{safari_prefix}Contents/Info.plist");
    let safari_res_prefix = format!("{safari_prefix}Contents/Resources/");

    let mut seen_names = HashSet::with_capacity(inner.len());
    let mut macos_entries = BTreeSet::new();
    let mut framework_entries = BTreeSet::new();
    let mut helper_entries = BTreeSet::new();
    let mut autofill_macos_entries = BTreeSet::new();
    let mut safari_macos_entries = BTreeSet::new();
    let mut info_plist_bytes: Option<Vec<u8>> = None;
    let mut autofill_info_plist_bytes: Option<Vec<u8>> = None;
    let mut safari_info_plist_bytes: Option<Vec<u8>> = None;
    let mut launch_agent_bytes: Option<Vec<u8>> = None;
    let mut icon_present = false;

    for index in 0..inner.len() {
        let mut entry = inner.by_index(index).map_err(|err| {
            SignError::ArchiveInvalid(format!("read Vault inner ZIP entry {index}: {err}"))
        })?;
        let name = entry
            .name()
            .map_err(|err| {
                SignError::ArchiveInvalid(format!(
                    "invalid Vault inner ZIP entry name at {index}: {err}"
                ))
            })?
            .into_owned();
        if name.is_empty()
            || name.starts_with('/')
            || name.contains('\\')
            || name.as_bytes().contains(&0)
            || name.split('/').any(|seg| seg == "..")
        {
            return Err(SignError::ArchiveInvalid(format!(
                "unsafe path {name:?} in Vault unsigned ZIP"
            )));
        }
        let folded_name = name.trim_end_matches('/').to_ascii_lowercase();
        if !seen_names.insert(folded_name) {
            return Err(SignError::ArchiveInvalid(format!(
                "duplicate or case-colliding entry {name:?} in Vault unsigned ZIP"
            )));
        }
        if name
            .split('/')
            .any(|seg| seg.eq_ignore_ascii_case("_CodeSignature"))
        {
            return Err(SignError::PolicyViolation(format!(
                "unsigned Vault ZIP unexpectedly contains code signature metadata {name:?}"
            )));
        }
        let lower_name = name.to_ascii_lowercase();
        if lower_name.ends_with(".provisionprofile") || lower_name.ends_with(".mobileprovision") {
            return Err(SignError::PolicyViolation(format!(
                "unsigned Vault ZIP unexpectedly contains provisioning profile {name:?}"
            )));
        }
        if name
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .is_some_and(|leaf| leaf.starts_with("._"))
        {
            return Err(SignError::ArchiveInvalid(format!(
                "AppleDouble entry {name:?} refused in Vault unsigned ZIP"
            )));
        }
        if name != policy.bundle_name() && !name.starts_with(&app_prefix) {
            return Err(SignError::ArchiveInvalid(format!(
                "unexpected top-level entry {name:?} outside {app_prefix:?} in Vault unsigned ZIP"
            )));
        }
        if entry.is_symlink()
            || entry
                .unix_mode()
                .is_some_and(|mode| (mode & 0o170_000) == 0o120_000)
        {
            return Err(SignError::ArchiveInvalid(format!(
                "symlink entry {name:?} refused in Vault unsigned ZIP"
            )));
        }
        if let Some(mode) = entry.unix_mode() {
            let kind = mode & 0o170_000;
            if kind != 0 && kind != 0o100_000 && kind != 0o040_000 {
                return Err(SignError::ArchiveInvalid(format!(
                    "non-regular entry {name:?} (mode {mode:#o}) in Vault unsigned ZIP"
                )));
            }
        }

        let rel_trimmed = name
            .strip_prefix(&app_prefix)
            .unwrap_or("")
            .trim_end_matches('/');
        let rel_lower = rel_trimmed.to_ascii_lowercase();
        if (rel_lower == "contents/plugins" || rel_lower.starts_with("contents/plugins/"))
            && rel_trimmed != "Contents/PlugIns"
        {
            let in_approved_appex = [VAULT_MAC_AUTOFILL_BUNDLE_PATH, VAULT_SAFARI_MAC_BUNDLE_PATH]
                .iter()
                .any(|appex| {
                    rel_trimmed == *appex
                        || rel_trimmed
                            .strip_prefix(appex)
                            .is_some_and(|after| after.starts_with('/'))
                });
            if !in_approved_appex {
                return Err(SignError::PolicyViolation(format!(
                    "unexpected entry {name:?} under Contents/PlugIns/ in Vault unsigned ZIP"
                )));
            }
        }
        if (rel_lower == "contents/library/launchagents"
            || rel_lower.starts_with("contents/library/launchagents/"))
            && rel_trimmed != "Contents/Library/LaunchAgents"
            && rel_trimmed != VAULT_CONNECTED_APPS_LAUNCH_AGENT_PATH
        {
            return Err(SignError::PolicyViolation(format!(
                "unexpected entry {name:?} under Contents/Library/LaunchAgents/ in Vault unsigned ZIP"
            )));
        }
        if (rel_lower == "contents/frameworks" || rel_lower.starts_with("contents/frameworks/"))
            && rel_trimmed != "Contents/Frameworks"
            && rel_trimmed != ApprovedHelper::VaultSshBridge.relative_path()
        {
            return Err(SignError::PolicyViolation(format!(
                "unexpected entry {name:?} under Contents/Frameworks/ in Vault unsigned ZIP"
            )));
        }
        if (rel_lower == "contents/helpers" || rel_lower.starts_with("contents/helpers/"))
            && rel_trimmed != "Contents/Helpers"
            && rel_trimmed != ApprovedHelper::VaultChromeBridge.relative_path()
        {
            return Err(SignError::PolicyViolation(format!(
                "unexpected entry {name:?} under Contents/Helpers/ in Vault unsigned ZIP"
            )));
        }

        if entry.is_dir() {
            continue;
        }

        if lower_name.ends_with(".js") {
            let allowed_js = name
                .strip_prefix(&safari_res_prefix)
                .is_some_and(|leaf| VAULT_SAFARI_ALLOWED_JS_FILES.contains(&leaf));
            if !allowed_js {
                return Err(SignError::PolicyViolation(format!(
                    "unexpected JavaScript file {name:?} in Vault unsigned ZIP"
                )));
            }
        }

        if rel_lower.starts_with("contents/macos/") {
            let Some(rel) = name.strip_prefix(&macos_prefix) else {
                return Err(SignError::PolicyViolation(format!(
                    "non-canonical path {name:?} under Contents/MacOS/"
                )));
            };
            if rel.is_empty() || rel.contains('/') {
                return Err(SignError::PolicyViolation(format!(
                    "unexpected nested path {name:?} under Contents/MacOS/"
                )));
            }
            macos_entries.insert(rel.to_owned());
        } else if rel_lower.starts_with("contents/frameworks/") {
            let Some(rel) = name.strip_prefix(&frameworks_prefix) else {
                return Err(SignError::PolicyViolation(format!(
                    "non-canonical path {name:?} under Contents/Frameworks/"
                )));
            };
            if rel.is_empty() || rel.contains('/') {
                return Err(SignError::PolicyViolation(format!(
                    "unexpected nested path {name:?} under Contents/Frameworks/"
                )));
            }
            framework_entries.insert(rel.to_owned());
        } else if rel_lower.starts_with("contents/helpers/") {
            let Some(rel) = name.strip_prefix(&helpers_prefix) else {
                return Err(SignError::PolicyViolation(format!(
                    "non-canonical path {name:?} under Contents/Helpers/"
                )));
            };
            if rel.is_empty() || rel.contains('/') {
                return Err(SignError::PolicyViolation(format!(
                    "unexpected nested path {name:?} under Contents/Helpers/"
                )));
            }
            helper_entries.insert(rel.to_owned());
        } else if rel_lower.starts_with(&autofill_macos_lower) {
            let Some(rel) = name.strip_prefix(&autofill_macos_prefix) else {
                return Err(SignError::PolicyViolation(format!(
                    "non-canonical path {name:?} under {VAULT_MAC_AUTOFILL_BUNDLE_PATH}/Contents/MacOS/"
                )));
            };
            if rel.is_empty() || rel.contains('/') {
                return Err(SignError::PolicyViolation(format!(
                    "unexpected nested path {name:?} under {VAULT_MAC_AUTOFILL_BUNDLE_PATH}/Contents/MacOS/"
                )));
            }
            autofill_macos_entries.insert(rel.to_owned());
        } else if rel_lower.starts_with(&safari_macos_lower) {
            let Some(rel) = name.strip_prefix(&safari_macos_prefix) else {
                return Err(SignError::PolicyViolation(format!(
                    "non-canonical path {name:?} under {VAULT_SAFARI_MAC_BUNDLE_PATH}/Contents/MacOS/"
                )));
            };
            if rel.is_empty() || rel.contains('/') {
                return Err(SignError::PolicyViolation(format!(
                    "unexpected nested path {name:?} under {VAULT_SAFARI_MAC_BUNDLE_PATH}/Contents/MacOS/"
                )));
            }
            safari_macos_entries.insert(rel.to_owned());
        } else if name == info_plist_path {
            let declared = entry.size();
            if declared == 0 || declared > MAX_COMMANDER_INFO_PLIST_BYTES {
                return Err(SignError::ArchiveInvalid(format!(
                    "Vault Info.plist size {declared} must be within 1..={MAX_COMMANDER_INFO_PLIST_BYTES}"
                )));
            }
            let mut raw = Vec::with_capacity(usize::try_from(declared).unwrap_or(0));
            (&mut entry)
                .take(MAX_COMMANDER_INFO_PLIST_BYTES.saturating_add(1))
                .read_to_end(&mut raw)
                .map_err(|err| {
                    SignError::ArchiveInvalid(format!("read Vault Info.plist: {err}"))
                })?;
            if raw.len() as u64 != declared {
                return Err(SignError::ArchiveInvalid(
                    "Vault Info.plist extracted length disagreed with ZIP header".into(),
                ));
            }
            info_plist_bytes = Some(raw);
        } else if name == autofill_info_plist_path {
            let declared = entry.size();
            if declared == 0 || declared > MAX_COMMANDER_CEF_HOST_INFO_PLIST_BYTES {
                return Err(SignError::ArchiveInvalid(format!(
                    "VaultMacAutoFill Info.plist size {declared} must be within 1..={MAX_COMMANDER_CEF_HOST_INFO_PLIST_BYTES}"
                )));
            }
            let mut raw = Vec::with_capacity(usize::try_from(declared).unwrap_or(0));
            (&mut entry)
                .take(MAX_COMMANDER_CEF_HOST_INFO_PLIST_BYTES.saturating_add(1))
                .read_to_end(&mut raw)
                .map_err(|err| {
                    SignError::ArchiveInvalid(format!("read VaultMacAutoFill Info.plist: {err}"))
                })?;
            if raw.len() as u64 != declared {
                return Err(SignError::ArchiveInvalid(
                    "VaultMacAutoFill Info.plist extracted length disagreed with ZIP header".into(),
                ));
            }
            autofill_info_plist_bytes = Some(raw);
        } else if name == safari_info_plist_path {
            let declared = entry.size();
            if declared == 0 || declared > MAX_COMMANDER_CEF_HOST_INFO_PLIST_BYTES {
                return Err(SignError::ArchiveInvalid(format!(
                    "VaultSafariMac Info.plist size {declared} must be within 1..={MAX_COMMANDER_CEF_HOST_INFO_PLIST_BYTES}"
                )));
            }
            let mut raw = Vec::with_capacity(usize::try_from(declared).unwrap_or(0));
            (&mut entry)
                .take(MAX_COMMANDER_CEF_HOST_INFO_PLIST_BYTES.saturating_add(1))
                .read_to_end(&mut raw)
                .map_err(|err| {
                    SignError::ArchiveInvalid(format!("read VaultSafariMac Info.plist: {err}"))
                })?;
            if raw.len() as u64 != declared {
                return Err(SignError::ArchiveInvalid(
                    "VaultSafariMac Info.plist extracted length disagreed with ZIP header".into(),
                ));
            }
            safari_info_plist_bytes = Some(raw);
        } else if name == launch_agent_path {
            let declared = entry.size();
            if declared == 0 || declared > VAULT_LAUNCH_AGENT_MAX_BYTES {
                return Err(SignError::ArchiveInvalid(format!(
                    "Vault connected-apps LaunchAgent plist size {declared} must be within 1..={VAULT_LAUNCH_AGENT_MAX_BYTES}"
                )));
            }
            let mut raw = Vec::with_capacity(usize::try_from(declared).unwrap_or(0));
            (&mut entry)
                .take(VAULT_LAUNCH_AGENT_MAX_BYTES.saturating_add(1))
                .read_to_end(&mut raw)
                .map_err(|err| {
                    SignError::ArchiveInvalid(format!(
                        "read Vault connected-apps LaunchAgent plist: {err}"
                    ))
                })?;
            if raw.len() as u64 != declared {
                return Err(SignError::ArchiveInvalid(
                    "Vault LaunchAgent plist extracted length disagreed with ZIP header".into(),
                ));
            }
            launch_agent_bytes = Some(raw);
        } else if name == icon_path {
            let declared = entry.size();
            if declared == 0 || declared > MAX_ARCHIVE_BYTES {
                return Err(SignError::PolicyViolation(format!(
                    "Vault app icon {icon_path:?} size {declared} must be non-empty and within bounds"
                )));
            }
            let mut probe = [0u8; 4];
            let read = entry.read(&mut probe).map_err(|err| {
                SignError::ArchiveInvalid(format!("read Vault app icon {icon_path:?}: {err}"))
            })?;
            if read == 0 {
                return Err(SignError::ArchiveInvalid(format!(
                    "Vault app icon {icon_path:?} extracted empty despite header size {declared}"
                )));
            }
            icon_present = true;
        }
    }

    if !icon_present {
        return Err(SignError::PolicyViolation(format!(
            "Vault unsigned ZIP is missing required app icon {icon_path}"
        )));
    }
    let expected_macos: BTreeSet<String> = [policy.bundle.executable_name().to_owned()].into();
    if macos_entries != expected_macos {
        return Err(SignError::PolicyViolation(format!(
            "Vault Contents/MacOS entries {macos_entries:?} did not match exact approved set {expected_macos:?}"
        )));
    }
    let expected_frameworks: BTreeSet<String> = ["libvault_ssh_bridge.dylib".to_owned()].into();
    if framework_entries != expected_frameworks {
        return Err(SignError::PolicyViolation(format!(
            "Vault Contents/Frameworks entries {framework_entries:?} did not match exact approved set {expected_frameworks:?}"
        )));
    }
    let expected_helpers: BTreeSet<String> = ["VaultChromeBridge".to_owned()].into();
    if helper_entries != expected_helpers {
        return Err(SignError::PolicyViolation(format!(
            "Vault Contents/Helpers entries {helper_entries:?} did not match exact approved set {expected_helpers:?}"
        )));
    }
    let expected_autofill_macos: BTreeSet<String> = ["VaultMacAutoFill".to_owned()].into();
    if autofill_macos_entries != expected_autofill_macos {
        return Err(SignError::PolicyViolation(format!(
            "VaultMacAutoFill Contents/MacOS entries {autofill_macos_entries:?} did not match exact approved set {expected_autofill_macos:?}"
        )));
    }
    let expected_safari_macos: BTreeSet<String> = ["VaultSafariMac".to_owned()].into();
    if safari_macos_entries != expected_safari_macos {
        return Err(SignError::PolicyViolation(format!(
            "VaultSafariMac Contents/MacOS entries {safari_macos_entries:?} did not match exact approved set {expected_safari_macos:?}"
        )));
    }

    let Some(plist_raw) = info_plist_bytes else {
        return Err(SignError::ArchiveInvalid(format!(
            "Vault unsigned ZIP is missing {info_plist_path}"
        )));
    };
    let plist_xml = std::str::from_utf8(&plist_raw).map_err(|_| {
        SignError::PolicyViolation("Vault Info.plist is not valid UTF-8 XML".into())
    })?;
    let plist = parse_top_level_plist_values(plist_xml)?;

    let require_str = |key: &str, want: &str| -> Result<(), SignError> {
        match plist.strings.get(key).map(String::as_str) {
            Some(actual) if actual == want => Ok(()),
            Some(actual) => Err(SignError::PolicyViolation(format!(
                "Vault Info.plist {key} ({actual:?}) does not match expected {want:?}"
            ))),
            None => Err(SignError::PolicyViolation(format!(
                "Vault Info.plist is missing required string key {key}"
            ))),
        }
    };
    require_str("CFBundleIdentifier", policy.bundle_id())?;
    require_str("CFBundleExecutable", policy.bundle.executable_name())?;
    require_str("CFBundleName", "Vault")?;
    require_str("CFBundleDisplayName", "Vault")?;
    require_str("CFBundlePackageType", "APPL")?;
    require_str("CFBundleShortVersionString", expected_version)?;
    require_str(policy.bundle.source_commit_plist_key(), expected_commit)?;
    require_str("VaultAppGroup", VAULT_APP_GROUP)?;
    require_str("VaultKeychainGroup", VAULT_SHARED_KEYCHAIN_GROUP)?;
    match plist.strings.get("CFBundleIconFile").map(String::as_str) {
        Some(actual) if policy.bundle.matches_icon_plist_value(actual) => {}
        Some(actual) => {
            return Err(SignError::PolicyViolation(format!(
                "Vault Info.plist CFBundleIconFile ({actual:?}) does not match expected {:?}",
                policy.bundle.icon_name()
            )));
        }
        None => {
            return Err(SignError::PolicyViolation(
                "Vault Info.plist is missing required string key CFBundleIconFile".into(),
            ));
        }
    }
    for key in &plist.present_keys {
        if VAULT_ALLOWED_INFO_PLIST_KEYS.contains(&key.as_str()) {
            continue;
        }
        let lower = key.to_ascii_lowercase();
        if lower.starts_with("orbit")
            || lower.starts_with("annotator")
            || lower.starts_with("operator")
            || lower.starts_with("vault")
            || lower.contains("cef")
            || lower.contains("chromium")
            || lower.contains("bootstrap")
        {
            return Err(SignError::PolicyViolation(format!(
                "Vault Info.plist contains disallowed key {key:?}"
            )));
        }
    }

    let Some(launch_agent_raw) = launch_agent_bytes else {
        return Err(SignError::ArchiveInvalid(format!(
            "Vault unsigned ZIP is missing {launch_agent_path}"
        )));
    };
    validate_vault_launch_agent_plist(&launch_agent_raw).map_err(SignError::PolicyViolation)?;

    let Some(autofill_raw) = autofill_info_plist_bytes else {
        return Err(SignError::ArchiveInvalid(format!(
            "Vault unsigned ZIP is missing {autofill_info_plist_path}"
        )));
    };
    validate_vault_appex_info_plist(
        ApprovedHelper::VaultMacAutoFill,
        &autofill_raw,
        expected_version,
    )
    .map_err(SignError::PolicyViolation)?;

    let Some(safari_raw) = safari_info_plist_bytes else {
        return Err(SignError::ArchiveInvalid(format!(
            "Vault unsigned ZIP is missing {safari_info_plist_path}"
        )));
    };
    validate_vault_appex_info_plist(
        ApprovedHelper::VaultSafariMac,
        &safari_raw,
        expected_version,
    )
    .map_err(SignError::PolicyViolation)?;

    Ok(())
}

struct TopLevelPlistValues {
    present_keys: BTreeSet<String>,
    strings: BTreeMap<String, String>,
    integers: BTreeMap<String, i64>,
}

fn unescape_xml_entities(input: &str) -> Result<String, SignError> {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        let Some(semi) = after.find(';') else {
            return Err(SignError::PolicyViolation(
                "unterminated XML entity in Commander Info.plist".into(),
            ));
        };
        let entity = &after[..semi];
        match entity {
            "amp" => out.push('&'),
            "lt" => out.push('<'),
            "gt" => out.push('>'),
            "quot" => out.push('"'),
            "apos" => out.push('\''),
            _ => {
                return Err(SignError::PolicyViolation(format!(
                    "unsupported XML entity &{entity}; in Commander Info.plist"
                )));
            }
        }
        rest = &after[semi + 1..];
    }
    out.push_str(rest);
    Ok(out)
}

fn parse_top_level_plist_values(xml: &str) -> Result<TopLevelPlistValues, SignError> {
    let mut s = xml.trim();
    let Some(plist_start) = s.find("<plist") else {
        return Err(SignError::PolicyViolation(
            "Commander Info.plist is not an XML property list".into(),
        ));
    };
    s = &s[plist_start..];
    let Some(plist_tag_end) = s.find('>') else {
        return Err(SignError::PolicyViolation(
            "malformed <plist> tag in Commander Info.plist".into(),
        ));
    };
    s = &s[plist_tag_end + 1..];
    let Some(plist_close) = s.rfind("</plist>") else {
        return Err(SignError::PolicyViolation(
            "missing </plist> closing tag in Commander Info.plist".into(),
        ));
    };
    s = s[..plist_close].trim();

    let mut cursor = 0usize;
    let mut depth = 0usize;
    let mut seen_root_dict = false;
    let mut pending_key: Option<String> = None;
    let mut present_keys = BTreeSet::new();
    let mut strings = BTreeMap::new();
    let mut integers = BTreeMap::new();

    while cursor < s.len() {
        let rest = &s[cursor..];
        let trimmed = rest.trim_start();
        cursor += rest.len() - trimmed.len();
        if cursor >= s.len() {
            break;
        }
        if s[cursor..].starts_with("<!--") {
            let Some(end) = s[cursor..].find("-->") else {
                return Err(SignError::PolicyViolation(
                    "unterminated XML comment in Commander Info.plist".into(),
                ));
            };
            cursor += end + 3;
            continue;
        }
        if !s[cursor..].starts_with('<') {
            return Err(SignError::PolicyViolation(
                "unexpected character data in Commander Info.plist".into(),
            ));
        }
        let Some(tag_end_rel) = s[cursor..].find('>') else {
            return Err(SignError::PolicyViolation(
                "unterminated XML tag in Commander Info.plist".into(),
            ));
        };
        let tag = s[cursor + 1..cursor + tag_end_rel].trim();
        cursor += tag_end_rel + 1;

        match tag {
            "dict" => {
                if depth == 0 {
                    if seen_root_dict {
                        return Err(SignError::PolicyViolation(
                            "Commander Info.plist has multiple root dicts".into(),
                        ));
                    }
                    seen_root_dict = true;
                } else if depth == 1 {
                    pending_key.take();
                }
                depth += 1;
            }
            "/dict" => {
                if depth == 0 {
                    return Err(SignError::PolicyViolation(
                        "unbalanced </dict> in Commander Info.plist".into(),
                    ));
                }
                depth -= 1;
            }
            "array" => {
                if depth == 0 {
                    return Err(SignError::PolicyViolation(
                        "Commander Info.plist root must be <dict>".into(),
                    ));
                }
                if depth == 1 {
                    pending_key.take();
                }
                depth += 1;
            }
            "/array" => {
                if depth == 0 {
                    return Err(SignError::PolicyViolation(
                        "unbalanced </array> in Commander Info.plist".into(),
                    ));
                }
                depth -= 1;
            }
            "dict/" | "array/" | "true/" | "false/" | "string/" | "data/" => {
                if depth == 1 {
                    if tag == "string/"
                        && let Some(key) = pending_key.take()
                    {
                        strings.insert(key, String::new());
                    } else {
                        pending_key.take();
                    }
                }
            }
            "key" => {
                let Some(end_rel) = s[cursor..].find("</key>") else {
                    return Err(SignError::PolicyViolation(
                        "unterminated <key> in Commander Info.plist".into(),
                    ));
                };
                let raw_key = &s[cursor..cursor + end_rel];
                cursor += end_rel + "</key>".len();
                if depth == 1 {
                    let key = unescape_xml_entities(raw_key)?;
                    if !present_keys.insert(key.clone()) {
                        return Err(SignError::PolicyViolation(format!(
                            "duplicate top-level key {key:?} in Commander Info.plist"
                        )));
                    }
                    pending_key = Some(key);
                }
            }
            "string" | "integer" | "real" | "date" | "data" => {
                let close = format!("</{tag}>");
                let Some(end_rel) = s[cursor..].find(&close) else {
                    return Err(SignError::PolicyViolation(format!(
                        "unterminated <{tag}> in Commander Info.plist"
                    )));
                };
                let raw_val = &s[cursor..cursor + end_rel];
                cursor += end_rel + close.len();
                if depth == 1
                    && let Some(key) = pending_key.take()
                {
                    if tag == "string" {
                        strings.insert(key, unescape_xml_entities(raw_val)?);
                    } else if tag == "integer" {
                        let parsed = raw_val.trim().parse::<i64>().map_err(|_| {
                            SignError::PolicyViolation(format!(
                                "invalid integer for {key:?} in Commander Info.plist"
                            ))
                        })?;
                        integers.insert(key, parsed);
                    }
                }
            }
            other => {
                return Err(SignError::PolicyViolation(format!(
                    "unsupported XML tag <{other}> in Commander Info.plist"
                )));
            }
        }
    }

    if !seen_root_dict || depth != 0 || pending_key.is_some() {
        return Err(SignError::PolicyViolation(
            "malformed root <dict> structure in Commander Info.plist".into(),
        ));
    }

    Ok(TopLevelPlistValues {
        present_keys,
        strings,
        integers,
    })
}

/// Snapshot of `mini`'s presence state used to wake `automation::run` via
/// `gateway.presence.changes()` only when `mini` itself changes (coming online, swapping, or
/// restarting into a new Technician revision/digest) without polling.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MiniPresenceSnapshot {
    pub online: bool,
    pub runtime_version: Option<String>,
    pub sha256: Option<String>,
    pub swapping: bool,
}

/// Captures `mini`'s current live presence posture from `gateway.presence`.
#[must_use]
pub(crate) fn snapshot_mini_presence(gateway: &AppState) -> MiniPresenceSnapshot {
    match gateway.presence.online_agent(SIGNING_HOST) {
        Some(hb) => MiniPresenceSnapshot {
            online: true,
            runtime_version: hb.runtime_version,
            sha256: hb.sha256,
            swapping: hb
                .install
                .as_ref()
                .is_some_and(|install| install.outcome == orbit_proto::InstallOutcome::Swapping),
        },
        None => MiniPresenceSnapshot {
            online: false,
            runtime_version: None,
            sha256: None,
            swapping: false,
        },
    }
}

/// Fleet readiness posture of `mini` before automatic signing spends a one-use idempotency key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SigningFleetReadiness {
    /// `mini` is registered, online, idle, and ready for this signing target.
    Ready,
    /// `mini` currently holds a node lock or has a running node operation (e.g. `tool.update`).
    BusyNode,
    /// `mini` currently holds the exclusive `MacosSigning` lock.
    BusySigning,
    /// `mini` is offline, swapping, or running an older/unverified Technician binary; wait for a
    /// `mini` presence change without spending a one-use signing key.
    WaitForPresence { code: &'static str, message: String },
    /// `mini` is unregistered or not a managed macOS agent node; defer without spending a key.
    NotConfigured { code: &'static str, message: String },
}

/// Checks existing fleet readiness on `mini` before automatic signing spends a one-use signing
/// key.
///
/// - **Darwin Technician:** NEVER relies on `node.version` / `hb.version` (which both report
///   `"0.1.0"` on live `mini` and `nick`) or stale `tool.installed_version`, and NEVER admits
///   arbitrary legacy workers. Requires a fresh online heartbeat with a 40-char `runtime_version`,
///   observed binary SHA-256, and confirmed managed `orbit-agent` `Tool` intent matching either:
///   1. The exact approved initial transition baseline (`13e0444d`) with exact confirmed binary
///      and tarball digests, SOLELY before `mini` has ever migrated to a confirmed signed Darwin
///      Technician worker (never re-admitted after migration); or
///   2. A previously confirmed, durably retained signed Darwin Technician worker whose verified
///      executable and tarball digests match live `mini` and whose provenance is on protected
///      `refs/heads/main`.
/// - **Agent Station, Commander Desktop, and Orbit.app:** independent of the app's `source_commit`
///   (so app-only commits ahead of the last agent release never stall, and protocol changes such
///   as newly added Station helpers never dispatch to a pre-update `mini`). Requires a fresh
///   online heartbeat reporting a 40-char `runtime_version` matching the Hub fleet rollout's
///   selected compatible `target_agent_sha` (or a safe descendant proven on `main`), plus a
///   healthy converged managed `orbit-agent` `Tool` (`status == "installed"`, `release.is_some()`,
///   `desired_version == installed_version == runtime_version`, and `hb.sha256` matching
///   `tool.confirmed_agent_binary()` when recorded).
pub(crate) async fn check_signing_fleet_ready(
    gateway: &AppState,
    database_path: &Path,
    target_agent_sha: Option<&str>,
    inspection: &SigningInspection,
    candidate: &VerifiedCiSigningInput,
) -> db::Result<SigningFleetReadiness> {
    let Some(node) = db::get_node(SIGNING_HOST).await? else {
        return Ok(SigningFleetReadiness::NotConfigured {
            code: "node.not_found",
            message: format!("approved signing node {SIGNING_HOST} is not registered"),
        });
    };
    if node.platform != "macos" || !node.agent {
        return Ok(SigningFleetReadiness::NotConfigured {
            code: error_code::HOST_REFUSED,
            message: format!("signing node {SIGNING_HOST} is not a managed macOS agent node"),
        });
    }
    if node.seal_key.is_none() {
        return Ok(SigningFleetReadiness::WaitForPresence {
            code: "node.offline",
            message: format!("signing node {SIGNING_HOST} has no recorded seal key yet"),
        });
    }
    let Some(hb) = gateway.presence.online_agent(SIGNING_HOST) else {
        return Ok(SigningFleetReadiness::WaitForPresence {
            code: "node.offline",
            message: format!("signing node {SIGNING_HOST} is offline or has no fresh heartbeat"),
        });
    };
    if gateway.locks.has_exclusive_node(SIGNING_HOST, None)
        || db::has_running_node_operation(SIGNING_HOST).await?
    {
        return Ok(SigningFleetReadiness::BusyNode);
    }
    if gateway
        .locks
        .held(&Key::new(ResourceKind::MacosSigning, SIGNING_HOST))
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
                "waiting for signing node {SIGNING_HOST} to finish active Technician swap"
            ),
        });
    }

    // Every mini signing product requires a fresh heartbeat reporting a real 40-char commit SHA
    // (never `node.version` / `hb.version` such as "0.1.0", and never stale
    // `tool.installed_version`).
    let Some(running_sha) = hb.runtime_version.as_deref() else {
        return Ok(SigningFleetReadiness::WaitForPresence {
            code: "macos_signing.signer_outdated",
            message: format!(
                "waiting for signing node {SIGNING_HOST} to report a fresh Technician source revision (reported version={:?}, runtime_version=None)",
                hb.version
            ),
        });
    };
    if !is_valid_source_commit(running_sha) {
        return Ok(SigningFleetReadiness::WaitForPresence {
            code: "macos_signing.signer_outdated",
            message: format!(
                "waiting for signing node {SIGNING_HOST} to report a 40-char commit runtime_version (got {running_sha:?})"
            ),
        });
    }

    match candidate.product {
        SigningProduct::DarwinTechnician => {
            return check_darwin_technician_signer_ready(
                gateway,
                database_path,
                inspection,
                candidate,
                running_sha,
                hb.sha256.as_deref(),
            )
            .await;
        }
        SigningProduct::AgentStation
        | SigningProduct::Commander
        | SigningProduct::OrbitApp
        | SigningProduct::RemoteControl
        | SigningProduct::Annotator
        | SigningProduct::Operator
        | SigningProduct::Vault => {
            // App signing capability depends strictly on the compatible Technician release
            // selected by this Hub's fleet rollout — never on the app's own `source_commit`, so
            // app-only builds ahead of the last agent commit sign immediately while protocol
            // updates never dispatch to a pre-update `mini`.
            let Some(expected_agent_sha) =
                target_agent_sha.filter(|sha| is_valid_source_commit(sha))
            else {
                return Ok(SigningFleetReadiness::WaitForPresence {
                    code: "macos_signing.signer_outdated",
                    message: format!(
                        "waiting for Hub fleet rollout to select a compatible Technician release for {SIGNING_HOST}"
                    ),
                });
            };
            let compatible = running_sha == expected_agent_sha
                || inspection.is_same_or_descendant_on_main(running_sha, expected_agent_sha);
            if !compatible {
                return Ok(SigningFleetReadiness::WaitForPresence {
                    code: "macos_signing.signer_outdated",
                    message: format!(
                        "waiting for signing node {SIGNING_HOST} to finish updating Technician to fleet-selected release {expected_agent_sha} (running={running_sha})"
                    ),
                });
            }
        }
        SigningProduct::CommanderIos | SigningProduct::OperatorIos | SigningProduct::VaultIos => {
            return Ok(SigningFleetReadiness::NotConfigured {
                code: error_code::POLICY_VIOLATION,
                message: format!(
                    "{} is orchestrated by Polar release, not mini signing",
                    candidate.product.id()
                ),
            });
        }
    }

    // Managed agent Tool state and confirmed binary digest check for Station, Commander, and Orbit.app.
    let tool = tools::find(SIGNING_HOST, tools::AGENT_MANAGER, tools::AGENT_PACKAGE).await?;
    let Some(tool) = tool else {
        return Ok(SigningFleetReadiness::WaitForPresence {
            code: "macos_signing.signer_outdated",
            message: format!(
                "waiting for signing node {SIGNING_HOST} managed orbit-agent tool registration"
            ),
        });
    };
    if matches!(tool.status.as_str(), "updating" | "installing") {
        return Ok(SigningFleetReadiness::WaitForPresence {
            code: "macos_signing.signer_updating",
            message: format!(
                "waiting for signing node {SIGNING_HOST} agent Tool status {:?} to finish",
                tool.status
            ),
        });
    }
    let converged = tool.status == "installed"
        && tool.release.is_some()
        && tool.installed_version.as_deref() == Some(running_sha)
        && tool.desired_version.as_deref() == Some(running_sha);
    if !converged {
        return Ok(SigningFleetReadiness::WaitForPresence {
            code: "macos_signing.signer_outdated",
            message: format!(
                "waiting for signing node {SIGNING_HOST} orbit-agent tool convergence (status={:?}, running={running_sha}, installed={:?}, desired={:?})",
                tool.status, tool.installed_version, tool.desired_version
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
                    "waiting for signing node {SIGNING_HOST} running binary digest to match confirmed Technician pin"
                ),
            });
        }
    }

    Ok(SigningFleetReadiness::Ready)
}

fn eq_hex_digest(actual: &str, expected: &str) -> bool {
    let actual_lower = actual.to_ascii_lowercase();
    let expected_lower = expected.to_ascii_lowercase();
    Sha256Hex::parse(&actual_lower).is_some()
        && Sha256Hex::parse(&expected_lower).is_some()
        && constant_time_eq(actual_lower.as_bytes(), expected_lower.as_bytes())
}

/// Returns `true` once `mini` has durably installed/migrated to any confirmed signed Darwin
/// Technician binary, permanently closing re-admission of the initial `13e0444d` baseline.
pub(crate) async fn mini_has_migrated_to_signed_worker() -> db::Result<bool> {
    let migrated_activity: Option<i64> = db::sql(
        "SELECT 1
         FROM activities a
         JOIN operations o ON o.id = a.operation_id
         WHERE a.command = ?1
           AND a.target_type = 'macos_agent_migration'
           AND a.target_node = ?2
           AND json_extract(a.properties, '$.outcome') = 'migrated'
           AND o.status = 'succeeded'
         LIMIT 1",
    )?
    .bind(MACOS_FIXED_PATH_AUDIT_COMMAND)
    .bind(SIGNING_HOST)
    .scalar()
    .await?;
    if migrated_activity.is_some() {
        return Ok(true);
    }

    let binary_policy = BinaryTarget::DarwinTechnician.policy();
    let app_policy = ReleaseTarget::OrbitAgent.policy();
    let signed_update: Option<i64> = db::sql(
        "SELECT 1
         FROM operations tu
         JOIN operations ms
           ON ms.kind = ?1
          AND ms.status = 'succeeded'
          AND (
            (
              json_extract(ms.result, '$.policy') = ?2
              AND json_extract(ms.result, '$.receipt.source_commit') = json_extract(tu.result, '$.installed_version')
              AND json_extract(ms.result, '$.receipt.sha256') = json_extract(tu.result, '$.source_sha256')
              AND json_extract(ms.result, '$.receipt.binary_sha256') = json_extract(tu.result, '$.binary_sha256')
            )
            OR (
              json_extract(ms.result, '$.policy') = ?9
              AND json_extract(ms.result, '$.source_commit') = json_extract(tu.result, '$.installed_version')
              AND json_extract(ms.result, '$.receipt.sha256') = json_extract(tu.result, '$.source_sha256')
            )
          )
         WHERE tu.node = ?3
           AND tu.kind IN (?4, ?5)
           AND tu.status = 'succeeded'
           AND json_extract(tu.params, '$.manager') = ?6
           AND json_extract(tu.params, '$.package') = ?7
           AND json_extract(tu.result, '$.installed_version') != ?8
           AND json_extract(tu.result, '$.binary_sha256') != json_extract(tu.result, '$.source_sha256')
         LIMIT 1",
    )?
    .bind(action::MACOS_APP_SIGN)
    .bind(binary_policy.id)
    .bind(SIGNING_HOST)
    .bind(crate::operations::tools::UPDATE)
    .bind(crate::operations::tools::INSTALL)
    .bind(tools::AGENT_MANAGER)
    .bind(tools::AGENT_PACKAGE)
    .bind(TRUSTED_BASELINE_SIGNER_COMMIT)
    .bind(app_policy.id)
    .scalar()
    .await?;
    Ok(signed_update.is_some())
}

async fn has_verified_main_signing_audit(
    source_commit: &str,
    operation_id: Uuid,
) -> db::Result<bool> {
    let found: Option<i64> = db::sql(
        "SELECT 1
         FROM activities
         WHERE command = ?1
           AND target_type = 'macos_signing'
           AND json_extract(properties, '$.product') = ?2
           AND json_extract(properties, '$.source_commit') = ?3
           AND json_extract(properties, '$.outcome') IN ('signed', 'replayed')
           AND operation_id = ?4
         LIMIT 1",
    )?
    .bind(AUDIT_COMMAND)
    .bind(SigningProduct::DarwinTechnician.id())
    .bind(source_commit)
    .bind(operation_id.to_string())
    .scalar()
    .await?;
    Ok(found.is_some())
}

/// Strictly validates `mini` as an authorized Darwin Technician signing worker:
/// - Initial transition ONLY: exact approved baseline commit (`13e0444d`) AND exact confirmed
///   observed binary + tarball digests, solely while `mini` has never migrated to a signed worker.
/// - Post-migration / steady state: previously confirmed, durably retained signed Darwin
///   Technician worker with matching live + confirmed binary and tarball digests and verified
///   `refs/heads/main` ancestry.
/// - Never admits arbitrary legacy/unsigned workers and never re-admits the old baseline after
///   migration.
async fn check_darwin_technician_signer_ready(
    gateway: &AppState,
    database_path: &Path,
    inspection: &SigningInspection,
    candidate: &VerifiedCiSigningInput,
    running_sha: &str,
    observed_binary_sha: Option<&str>,
) -> db::Result<SigningFleetReadiness> {
    let outdated = |message: String| SigningFleetReadiness::WaitForPresence {
        code: "macos_signing.signer_outdated",
        message,
    };

    if !inspection
        .main_commits
        .iter()
        .any(|sha| sha == &candidate.source_commit)
    {
        return Ok(outdated(format!(
            "refusing Darwin Technician signing: candidate {} is not proven on refs/heads/main",
            candidate.source_commit
        )));
    }

    let Some(running_binary_sha) = observed_binary_sha.filter(|s| {
        let lower = s.to_ascii_lowercase();
        Sha256Hex::parse(&lower).is_some()
    }) else {
        return Ok(outdated(format!(
            "waiting for signing node {SIGNING_HOST} to report a valid observed Technician binary SHA-256"
        )));
    };

    let Some(tool) = tools::find(SIGNING_HOST, tools::AGENT_MANAGER, tools::AGENT_PACKAGE).await?
    else {
        return Ok(outdated(format!(
            "waiting for signing node {SIGNING_HOST} managed orbit-agent tool registration"
        )));
    };
    if matches!(tool.status.as_str(), "updating" | "installing") {
        return Ok(SigningFleetReadiness::WaitForPresence {
            code: "macos_signing.signer_updating",
            message: format!(
                "waiting for signing node {SIGNING_HOST} agent Tool status {:?} to finish",
                tool.status
            ),
        });
    }
    // Validate against the exact `confirmed_intent` of the running release (rather than
    // `tool.status`, `tool.desired_version`, or `tool.confirmed_agent_binary()`), so a failed
    // swap that rolled `mini` back onto a verified previous release (`status = "failed"`,
    // `desired_version = N`) does not lock `mini` out from signing fix release `N+1`.
    let Some(confirmed) = tool.confirmed_intent.as_ref() else {
        return Ok(outdated(format!(
            "waiting for signing node {SIGNING_HOST} confirmed orbit-agent intent"
        )));
    };
    if confirmed.installed_version.as_deref() != Some(running_sha)
        || confirmed.desired_version.as_deref() != Some(running_sha)
    {
        return Ok(outdated(format!(
            "waiting for signing node {SIGNING_HOST} confirmed_intent version to match running Technician (running={running_sha}, confirmed_installed={:?}, confirmed_desired={:?})",
            confirmed.installed_version, confirmed.desired_version
        )));
    }
    let Some(confirmed_release) = confirmed.release.as_ref().filter(|rel| {
        (rel.source == tools::AGENT_PACKAGE
            || rel.source == orbit_gateway_core::release_assets::DARWIN_APP_BUNDLE_SOURCE)
            && rel.unit.is_none()
    }) else {
        return Ok(outdated(format!(
            "waiting for signing node {SIGNING_HOST} valid confirmed_intent release pin"
        )));
    };
    let Some(confirmed_binary) = confirmed.binary_sha256.as_deref() else {
        return Ok(outdated(format!(
            "waiting for signing node {SIGNING_HOST} confirmed_intent binary digest"
        )));
    };
    if !eq_hex_digest(running_binary_sha, confirmed_binary) {
        return Ok(outdated(format!(
            "waiting for signing node {SIGNING_HOST} running binary digest to match confirmed Technician intent"
        )));
    }

    let migrated = mini_has_migrated_to_signed_worker().await?;

    if running_sha == TRUSTED_BASELINE_SIGNER_COMMIT {
        if migrated {
            return Ok(outdated(format!(
                "refusing legacy baseline Technician {TRUSTED_BASELINE_SIGNER_COMMIT} on {SIGNING_HOST} after migration to a signed worker"
            )));
        }
        if confirmed_release.source != tools::AGENT_PACKAGE {
            return Ok(outdated(format!(
                "refusing baseline Technician {TRUSTED_BASELINE_SIGNER_COMMIT} on {SIGNING_HOST}: confirmed release source {:?} does not match legacy baseline",
                confirmed_release.source
            )));
        }
        if !eq_hex_digest(confirmed_binary, TRUSTED_BASELINE_SIGNER_BINARY_SHA256)
            || !eq_hex_digest(
                &confirmed_release.sha256,
                TRUSTED_BASELINE_SIGNER_TARBALL_SHA256,
            )
        {
            return Ok(outdated(format!(
                "refusing baseline Technician {TRUSTED_BASELINE_SIGNER_COMMIT} on {SIGNING_HOST}: observed or confirmed digests do not match approved baseline"
            )));
        }
        if candidate.source_commit == TRUSTED_BASELINE_SIGNER_COMMIT {
            return Ok(outdated(format!(
                "refusing to re-sign baseline commit {TRUSTED_BASELINE_SIGNER_COMMIT} on {SIGNING_HOST}"
            )));
        }
        if inspection
            .main_commits
            .iter()
            .any(|sha| sha == TRUSTED_BASELINE_SIGNER_COMMIT)
            && !inspection.is_same_or_descendant_on_main(
                &candidate.source_commit,
                TRUSTED_BASELINE_SIGNER_COMMIT,
            )
        {
            return Ok(outdated(format!(
                "refusing Darwin Technician candidate {} that does not descend from baseline {TRUSTED_BASELINE_SIGNER_COMMIT} on main",
                candidate.source_commit
            )));
        }
        return Ok(SigningFleetReadiness::Ready);
    }

    // Post-migration / non-baseline path: require a previously confirmed, durably retained signed
    // Darwin Technician worker matching live observed + confirmed digests and trusted `main`
    // provenance. Arbitrary legacy or unsigned workers are refused.
    let hub = match hub_caller(gateway).await {
        Ok(caller) => caller,
        Err(err) => {
            return Ok(outdated(format!(
                "cannot verify signed Technician worker provenance on {SIGNING_HOST}: {err}"
            )));
        }
    };
    let storage_root = match retention_storage_root(database_path) {
        Ok(root) => root,
        Err(err) => {
            return Ok(outdated(format!(
                "cannot resolve retained signing storage while verifying {SIGNING_HOST}: {err}"
            )));
        }
    };
    let retained = match lookup_retained_darwin_technician(
        gateway,
        &hub,
        running_sha,
        &storage_root,
    )
    .await
    {
        Ok(Some(retained)) => retained,
        Ok(None) => {
            return Ok(outdated(format!(
                "refusing unverified Technician worker {running_sha} on {SIGNING_HOST}: no confirmed retained signed Darwin Technician exists for running commit"
            )));
        }
        Err(err) => {
            return Ok(outdated(format!(
                "refusing Technician worker {running_sha} on {SIGNING_HOST}: retained signed provenance verification failed ({err})"
            )));
        }
    };

    if retained.source_commit() != running_sha
        || retained.repository() != APPROVED_REPOSITORY
        || confirmed_release.source != retained.release_source()
        || eq_hex_digest(
            retained.binary_sha256().as_str(),
            retained.archive_sha256().as_str(),
        )
        || !eq_hex_digest(confirmed_binary, retained.binary_sha256().as_str())
        || !eq_hex_digest(
            &confirmed_release.sha256,
            retained.archive_sha256().as_str(),
        )
    {
        return Ok(outdated(format!(
            "refusing Technician worker {running_sha} on {SIGNING_HOST}: running or confirmed digests do not match confirmed signed worker"
        )));
    }

    let on_main = inspection.main_commits.iter().any(|sha| sha == running_sha)
        || has_verified_main_signing_audit(running_sha, retained.operation_id()).await?;
    if !on_main {
        return Ok(outdated(format!(
            "refusing signed Technician worker {running_sha} on {SIGNING_HOST}: running commit lacks verified refs/heads/main provenance"
        )));
    }

    Ok(SigningFleetReadiness::Ready)
}

/// Outcome of one automatic macOS signing reconciliation pass inside `automation::tick`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReconcileOutcome {
    /// Nothing needed signing, or every eligible product settled (signed/replayed/recorded error).
    Idle,
    /// A verified retained Darwin Technician signed artifact was just produced or replayed;
    /// release automation should immediately recheck fleet rollout even when Linux is current.
    RecheckFleet,
    /// `mini` has a running node operation (e.g. Technician `tool.update`); wait for `mini` lock.
    WaitForMiniNode,
    /// `mini` is currently running a signing operation; wait for `MacosSigning` lock release.
    WaitForMiniSigning,
    /// `mini` is offline, swapping, or running an older Technician revision; wake on
    /// `gateway.presence.changes()` when `mini`'s posture changes.
    WaitForMiniPresence(MiniPresenceSnapshot),
    /// One or more candidates hit a deterministic pre-signing environmental refusal
    /// (`macos_signing.session_unavailable` or `macos_signing.identity_unavailable`) and scheduled
    /// a bounded retry at `deadline` (even when webhooks disable the periodic fallback timer).
    RetryAfter {
        deadline: Instant,
        presence: MiniPresenceSnapshot,
    },
}

/// Reconciles automated Hub signing for Agent Station, Darwin Technician, and Commander Desktop
/// inside the enabled, adopted, unpaused release automation loop using the production
/// [`RecoveryPolicy`].
///
/// Errors are recorded truthfully in `activities` and logged, and NEVER pause or block main
/// Gateway / fleet release automation.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "production automation calls reconcile_products so Chromium runs between Station/Technician and Commander"
    )
)]
pub(crate) async fn reconcile<D, F, G, GF>(
    gateway: &AppState,
    database_path: &Path,
    target_agent_sha: Option<&str>,
    inspection: &SigningInspection,
    timeouts: SigningTimeouts,
    gate_open: G,
    download_zip: D,
) -> db::Result<ReconcileOutcome>
where
    G: FnMut() -> GF + Send,
    GF: Future<Output = db::Result<bool>> + Send,
    D: FnMut(&VerifiedCiSigningInput, &Path) -> F + Send,
    F: Future<Output = Result<DownloadedArtifactZip, ArtifactDownloadError>> + Send,
{
    reconcile_products_with_policy(
        gateway,
        database_path,
        target_agent_sha,
        inspection,
        &MINI_SIGNING_PRODUCTS,
        timeouts,
        RecoveryPolicy::default(),
        gate_open,
        download_zip,
    )
    .await
}

#[expect(
    clippy::too_many_arguments,
    reason = "reconciles a selected product subset so Station/Technician, Chromium, and Commander stay error-isolated"
)]
pub(crate) async fn reconcile_products<D, F, G, GF>(
    gateway: &AppState,
    database_path: &Path,
    target_agent_sha: Option<&str>,
    inspection: &SigningInspection,
    products: &[SigningProduct],
    timeouts: SigningTimeouts,
    gate_open: G,
    download_zip: D,
) -> db::Result<ReconcileOutcome>
where
    G: FnMut() -> GF + Send,
    GF: Future<Output = db::Result<bool>> + Send,
    D: FnMut(&VerifiedCiSigningInput, &Path) -> F + Send,
    F: Future<Output = Result<DownloadedArtifactZip, ArtifactDownloadError>> + Send,
{
    Box::pin(reconcile_products_with_policy(
        gateway,
        database_path,
        target_agent_sha,
        inspection,
        products,
        timeouts,
        RecoveryPolicy::default(),
        gate_open,
        download_zip,
    ))
    .await
}

#[cfg(test)]
#[expect(
    clippy::too_many_arguments,
    reason = "injectable RecoveryPolicy entry point for deterministic recovery tests"
)]
pub(crate) async fn reconcile_with_policy<D, F, G, GF>(
    gateway: &AppState,
    database_path: &Path,
    target_agent_sha: Option<&str>,
    inspection: &SigningInspection,
    timeouts: SigningTimeouts,
    recovery: RecoveryPolicy,
    gate_open: G,
    download_zip: D,
) -> db::Result<ReconcileOutcome>
where
    G: FnMut() -> GF + Send,
    GF: Future<Output = db::Result<bool>> + Send,
    D: FnMut(&VerifiedCiSigningInput, &Path) -> F + Send,
    F: Future<Output = Result<DownloadedArtifactZip, ArtifactDownloadError>> + Send,
{
    Box::pin(reconcile_products_with_policy(
        gateway,
        database_path,
        target_agent_sha,
        inspection,
        &MINI_SIGNING_PRODUCTS,
        timeouts,
        recovery,
        gate_open,
        download_zip,
    ))
    .await
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal product-subset reconciliation with injectable RecoveryPolicy for tests"
)]
async fn reconcile_products_with_policy<D, F, G, GF>(
    gateway: &AppState,
    database_path: &Path,
    target_agent_sha: Option<&str>,
    inspection: &SigningInspection,
    products: &[SigningProduct],
    timeouts: SigningTimeouts,
    recovery: RecoveryPolicy,
    mut gate_open: G,
    mut download_zip: D,
) -> db::Result<ReconcileOutcome>
where
    G: FnMut() -> GF + Send,
    GF: Future<Output = db::Result<bool>> + Send,
    D: FnMut(&VerifiedCiSigningInput, &Path) -> F + Send,
    F: Future<Output = Result<DownloadedArtifactZip, ArtifactDownloadError>> + Send,
{
    let mut recheck_fleet = false;
    let mut wait_mini_node = false;
    let mut wait_mini_signing = false;
    let mut wait_presence: Option<MiniPresenceSnapshot> = None;
    let mut earliest_retry: Option<Instant> = None;

    for &product in products {
        if !gate_open().await? {
            return Ok(ReconcileOutcome::Idle);
        }

        match inspection.get(product) {
            ProductDiscovery::None => {}
            ProductDiscovery::Rejected(err) => {
                record_rejection_if_new(product, err).await?;
            }
            ProductDiscovery::Candidate(candidate) => {
                let outcome = reconcile_candidate(
                    gateway,
                    database_path,
                    target_agent_sha,
                    inspection,
                    candidate,
                    timeouts,
                    recovery,
                    &mut gate_open,
                    &mut download_zip,
                )
                .await?;
                match outcome {
                    CandidateOutcome::Done => {}
                    CandidateOutcome::DarwinTechnicianReady => recheck_fleet = true,
                    CandidateOutcome::WaitForMiniNode => wait_mini_node = true,
                    CandidateOutcome::WaitForMiniSigning => wait_mini_signing = true,
                    CandidateOutcome::WaitForMiniPresence(snapshot) => {
                        wait_presence = Some(snapshot);
                    }
                    CandidateOutcome::RetryAfter(deadline) => {
                        earliest_retry = Some(match earliest_retry {
                            Some(existing) => existing.min(deadline),
                            None => deadline,
                        });
                    }
                }
            }
        }
    }

    if recheck_fleet {
        Ok(ReconcileOutcome::RecheckFleet)
    } else if wait_mini_signing {
        Ok(ReconcileOutcome::WaitForMiniSigning)
    } else if wait_mini_node {
        Ok(ReconcileOutcome::WaitForMiniNode)
    } else if let Some(deadline) = earliest_retry {
        Ok(ReconcileOutcome::RetryAfter {
            deadline,
            presence: wait_presence.unwrap_or_else(|| snapshot_mini_presence(gateway)),
        })
    } else if let Some(presence) = wait_presence {
        Ok(ReconcileOutcome::WaitForMiniPresence(presence))
    } else {
        Ok(ReconcileOutcome::Idle)
    }
}

enum CandidateOutcome {
    Done,
    DarwinTechnicianReady,
    WaitForMiniNode,
    WaitForMiniSigning,
    WaitForMiniPresence(MiniPresenceSnapshot),
    RetryAfter(Instant),
}

/// Pre-download inspection of existing primary + recovery idempotency slots in SQLite.
enum PreDownloadSlotState {
    /// No slots exist yet; ready to spend primary slot 0 (requires fleet readiness first).
    Fresh,
    /// A slot is already `Succeeded` or terminally failed; proceed to download so exact input
    /// bytes can be verified for replay or `operation.idempotency_conflict`.
    VerifyExisting,
    /// A slot is currently `Queued` or `Running`.
    InProgress,
    /// Prior slot(s) failed with a recoverable environmental refusal and cooldown has elapsed;
    /// ready to spend the next recovery slot after verifying fleet readiness and byte match.
    ReadyForRecovery { next_attempt: u32 },
    /// Prior slot failed with a recoverable environmental refusal and cooldown has not elapsed yet.
    CoolingDown {
        last_attempt: u32,
        last_key: String,
        last_operation_id: Uuid,
        error_code: String,
        next_retry_at: DateTime<Utc>,
        deadline: Instant,
    },
    /// All bounded recovery attempts were consumed by environmental refusals.
    BudgetExhausted {
        last_key: String,
        last_operation_id: Uuid,
        error_code: String,
    },
}

/// Post-download slot decision after verifying bound input bytes against every prior slot.
enum ResolvedSlot {
    /// Dispatch or replay via `sign_artifact_retained_with_timeouts` using `(attempt, key)`.
    UseKey { attempt: u32, key: String },
    /// A prior slot is still `Queued` or `Running`.
    InProgress,
    /// Changed bytes for the same `(product, source_commit)` disagreed with an earlier slot.
    Conflict {
        conflicting_key: String,
        message: String,
    },
    /// Cooldown for the next recovery slot has not elapsed yet.
    CoolingDown {
        last_attempt: u32,
        last_key: String,
        last_operation_id: Uuid,
        error_code: String,
        next_retry_at: DateTime<Utc>,
        deadline: Instant,
    },
    /// Bounded environmental recovery budget is exhausted.
    BudgetExhausted {
        last_key: String,
        last_operation_id: Uuid,
        error_code: String,
    },
}

async fn peek_slot_state(
    caller_scope: &str,
    candidate: &VerifiedCiSigningInput,
    recovery: RecoveryPolicy,
) -> db::Result<PreDownloadSlotState> {
    let mut last_recoverable: Option<(u32, String, Operation)> = None;

    for attempt in 0..=recovery.max_recovery_attempts {
        let key = slot_idempotency_key(candidate.product, &candidate.source_commit, attempt);
        let Some(rec) = idb::find(caller_scope, action::MACOS_APP_SIGN, &key).await? else {
            break;
        };
        let Some(op) = db::get_operation(rec.operation_id).await? else {
            return Ok(PreDownloadSlotState::VerifyExisting);
        };
        match op.status {
            Status::Queued | Status::Running => return Ok(PreDownloadSlotState::InProgress),
            Status::Succeeded | Status::Cancelled => {
                return Ok(PreDownloadSlotState::VerifyExisting);
            }
            Status::Failed => {
                if is_recoverable_environment_error(op.error_code.as_deref()) {
                    last_recoverable = Some((attempt, key, op));
                } else {
                    return Ok(PreDownloadSlotState::VerifyExisting);
                }
            }
        }
    }

    let Some((last_attempt, last_key, last_op)) = last_recoverable else {
        return Ok(PreDownloadSlotState::Fresh);
    };
    let next_attempt = last_attempt.saturating_add(1);
    let err_code = last_op
        .error_code
        .clone()
        .unwrap_or_else(|| error_code::SESSION_UNAVAILABLE.to_owned());
    if next_attempt > recovery.max_recovery_attempts {
        return Ok(PreDownloadSlotState::BudgetExhausted {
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
        return Ok(PreDownloadSlotState::CoolingDown {
            last_attempt,
            last_key,
            last_operation_id: last_op.id,
            error_code: err_code,
            next_retry_at,
            deadline: Instant::now() + remaining,
        });
    }

    Ok(PreDownloadSlotState::ReadyForRecovery { next_attempt })
}

async fn resolve_signing_slot(
    caller_scope: &str,
    candidate: &VerifiedCiSigningInput,
    bound: &BoundSigningInput,
    recovery: RecoveryPolicy,
) -> db::Result<ResolvedSlot> {
    let mut last_recoverable: Option<(u32, String, Operation)> = None;

    for attempt in 0..=recovery.max_recovery_attempts {
        let key = slot_idempotency_key(candidate.product, &candidate.source_commit, attempt);
        let Some(rec) = idb::find(caller_scope, action::MACOS_APP_SIGN, &key).await? else {
            break;
        };
        let Some(op) = db::get_operation(rec.operation_id).await? else {
            return Ok(ResolvedSlot::UseKey { attempt, key });
        };

        // Enforce strict input consistency across EVERY prior slot so changed unsigned bytes for
        // the same `(product, source_commit)` ALWAYS fail with `operation.idempotency_conflict`
        // and can never bypass conflict detection through a recovery slot `:r{k}`.
        if !operation_matches_bound_input(&op, bound) {
            return Ok(ResolvedSlot::Conflict {
                conflicting_key: key,
                message: format!(
                    "unsigned input bytes or release metadata for {}:{} disagreed with prior signing operation {}",
                    candidate.product.id(),
                    candidate.source_commit,
                    op.id
                ),
            });
        }

        match op.status {
            Status::Queued | Status::Running => return Ok(ResolvedSlot::InProgress),
            Status::Succeeded | Status::Cancelled => {
                return Ok(ResolvedSlot::UseKey { attempt, key });
            }
            Status::Failed => {
                if is_recoverable_environment_error(op.error_code.as_deref()) {
                    last_recoverable = Some((attempt, key, op));
                } else {
                    // Non-environmental failure (e.g. operation.timed_out, sign_failed,
                    // verify_failed, output_mismatch): strictly terminal, never allocate `:r{k}`.
                    return Ok(ResolvedSlot::UseKey { attempt, key });
                }
            }
        }
    }

    let Some((last_attempt, last_key, last_op)) = last_recoverable else {
        return Ok(ResolvedSlot::UseKey {
            attempt: 0,
            key: slot_idempotency_key(candidate.product, &candidate.source_commit, 0),
        });
    };

    let next_attempt = last_attempt.saturating_add(1);
    let err_code = last_op
        .error_code
        .clone()
        .unwrap_or_else(|| error_code::SESSION_UNAVAILABLE.to_owned());
    if next_attempt > recovery.max_recovery_attempts {
        return Ok(ResolvedSlot::BudgetExhausted {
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
        return Ok(ResolvedSlot::CoolingDown {
            last_attempt,
            last_key,
            last_operation_id: last_op.id,
            error_code: err_code,
            next_retry_at,
            deadline: Instant::now() + remaining,
        });
    }

    Ok(ResolvedSlot::UseKey {
        attempt: next_attempt,
        key: slot_idempotency_key(candidate.product, &candidate.source_commit, next_attempt),
    })
}

fn operation_matches_bound_input(op: &Operation, bound: &BoundSigningInput) -> bool {
    let policy_matches = op
        .input
        .get("policy")
        .and_then(Value::as_str)
        .is_some_and(|p| p == bound.artifact.policy_id());
    let commit_matches = op
        .input
        .get("source_commit")
        .and_then(Value::as_str)
        .is_some_and(|c| c == bound.artifact.source_commit());
    let sha_matches = op
        .input
        .get("input")
        .and_then(|v| v.get("sha256"))
        .and_then(Value::as_str)
        .is_some_and(|s| constant_time_eq(s.as_bytes(), bound.input_sha256.as_str().as_bytes()));
    let bytes_matches = op
        .input
        .get("input")
        .and_then(|v| v.get("bytes"))
        .and_then(Value::as_u64)
        .is_some_and(|b| b == bound.input_bytes);
    let version_matches = match bound.artifact.release_version() {
        Some(expected) => op
            .input
            .get("release_version")
            .and_then(Value::as_str)
            .is_some_and(|v| v == expected),
        None => op.input.get("release_version").is_none(),
    };
    let cef_matches = match bound.artifact.signed_cef_runtime() {
        Some(expected) => op
            .input
            .get("signed_cef_runtime")
            .and_then(|v| serde_json::from_value::<SignedCefRuntimeBinding>(v.clone()).ok())
            .is_some_and(|actual| actual == *expected),
        None => op
            .input
            .get("signed_cef_runtime")
            .is_none_or(Value::is_null),
    };
    policy_matches
        && commit_matches
        && sha_matches
        && bytes_matches
        && version_matches
        && cef_matches
}

fn chrono_duration(duration: Duration) -> TimeDelta {
    TimeDelta::from_std(duration).unwrap_or_else(|_| TimeDelta::seconds(3600))
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal per-candidate reconciliation with injectable test hooks"
)]
async fn reconcile_candidate<D, F, G, GF>(
    gateway: &AppState,
    database_path: &Path,
    target_agent_sha: Option<&str>,
    inspection: &SigningInspection,
    candidate: &VerifiedCiSigningInput,
    timeouts: SigningTimeouts,
    recovery: RecoveryPolicy,
    gate_open: &mut G,
    download_zip: &mut D,
) -> db::Result<CandidateOutcome>
where
    G: FnMut() -> GF + Send,
    GF: Future<Output = db::Result<bool>> + Send,
    D: FnMut(&VerifiedCiSigningInput, &Path) -> F + Send,
    F: Future<Output = Result<DownloadedArtifactZip, ArtifactDownloadError>> + Send,
{
    let primary_key = idempotency_key(candidate.product, &candidate.source_commit);
    let hub = match hub_caller(gateway).await {
        Ok(caller) => caller,
        Err(err) => {
            record_sign_error(candidate, &primary_key, None, None, &err).await?;
            return Ok(CandidateOutcome::Done);
        }
    };

    // Steady-state shortcut: if this exact immutable CI artifact `(run_id, run_attempt,
    // artifact_id, artifact_digest_sha256)` already has a terminal outcome recorded in SQLite
    // (backed by a settled `Succeeded` Operation when signed/replayed), skip re-downloading.
    // Never shortcuts on `recoverable` or `transient` outcomes.
    if already_handled_exact_artifact(&hub.idempotency_scope, candidate).await? {
        return Ok(CandidateOutcome::Done);
    }

    // Commander Desktop requires a locally verified, publicly verified published Chromium (CEF)
    // runtime binding matching the settled retained Chromium signing Operation's receipt (zero
    // fresh CEF network calls). When absent, defer cleanly without downloading, spending a key,
    // or blocking Station, Technician, Polar, Chromium, or main releases.
    let expected_cef = if candidate.product == SigningProduct::Commander {
        let chromium_policy = chromium_auto::compiled_policy();
        match chromium_auto::resolve_verified_published_cef_binding(
            database_path,
            &hub.idempotency_scope,
            &chromium_policy,
        )
        .await?
        {
            PublishedCefRuntime::Verified(binding) => Some(binding),
            PublishedCefRuntime::Missing => {
                let msg = format!(
                    "deferring Commander signing: no publicly verified published Chromium runtime record exists yet for pinned CEF {} ({})",
                    chromium_policy.cef_version, chromium_policy.platform
                );
                tracing::info!(
                    product = candidate.product.id(),
                    commit = %candidate.source_commit,
                    run_id = candidate.run_id,
                    artifact_id = candidate.artifact_id,
                    %msg,
                    "deferring Commander automatic signing until published Chromium runtime is verified"
                );
                record_audit_if_new(
                    candidate,
                    &primary_key,
                    "transient",
                    "failed",
                    Some("macos_signing.cef_runtime_missing"),
                    Some(&msg),
                    None,
                    None,
                )
                .await?;
                return Ok(CandidateOutcome::Done);
            }
            PublishedCefRuntime::Unavailable { code, message } => {
                if let Some(deadline) = pending_pre_admission_retry_cooldown(
                    &hub.idempotency_scope,
                    candidate,
                    &primary_key,
                )
                .await?
                {
                    return Ok(CandidateOutcome::RetryAfter(deadline));
                }
                tracing::warn!(
                    product = candidate.product.id(),
                    commit = %candidate.source_commit,
                    run_id = candidate.run_id,
                    artifact_id = candidate.artifact_id,
                    error_code = code,
                    %message,
                    "deferring Commander signing: local published Chromium metadata temporarily unavailable"
                );
                let err = SignError::TransferFailed {
                    code,
                    message: message.clone(),
                };
                if let Some(outcome) = handle_pre_admission_retryable(
                    &hub.idempotency_scope,
                    candidate,
                    &primary_key,
                    None,
                    None,
                    &err,
                    recovery,
                )
                .await?
                {
                    return Ok(outcome);
                }
                record_audit_if_new(
                    candidate,
                    &primary_key,
                    "transient",
                    "failed",
                    Some(code),
                    Some(&message),
                    None,
                    None,
                )
                .await?;
                return Ok(CandidateOutcome::Done);
            }
            PublishedCefRuntime::Invalid { code, message } => {
                tracing::warn!(
                    product = candidate.product.id(),
                    commit = %candidate.source_commit,
                    run_id = candidate.run_id,
                    artifact_id = candidate.artifact_id,
                    error_code = code,
                    %message,
                    "refusing Commander signing: local published Chromium record failed consistency verification"
                );
                record_audit_if_new(
                    candidate,
                    &primary_key,
                    "failed",
                    "failed",
                    Some(code),
                    Some(&message),
                    None,
                    None,
                )
                .await?;
                return Ok(CandidateOutcome::Done);
            }
        }
    } else {
        None
    };

    // Inspect existing slots BEFORE downloading or spending a fresh one-use signing key.
    let active_pre_admission_key = match peek_slot_state(
        &hub.idempotency_scope,
        candidate,
        recovery,
    )
    .await?
    {
        PreDownloadSlotState::InProgress => return Ok(CandidateOutcome::WaitForMiniSigning),
        PreDownloadSlotState::CoolingDown {
            last_attempt,
            last_key,
            last_operation_id,
            error_code: code,
            next_retry_at,
            deadline,
        } => {
            record_recoverable_if_new(
                candidate,
                &last_key,
                last_attempt,
                recovery.max_recovery_attempts,
                last_operation_id,
                &code,
                &format!(
                    "waiting until {} to retry after {code} on {SIGNING_HOST}",
                    next_retry_at.to_rfc3339()
                ),
                next_retry_at,
                None,
                None,
            )
            .await?;
            return Ok(CandidateOutcome::RetryAfter(deadline));
        }
        PreDownloadSlotState::BudgetExhausted {
            last_key,
            last_operation_id,
            error_code: code,
        } => {
            record_recovery_exhausted(
                candidate,
                &last_key,
                recovery.max_recovery_attempts,
                last_operation_id,
                &code,
                None,
                None,
            )
            .await?;
            return Ok(CandidateOutcome::Done);
        }
        slot @ (PreDownloadSlotState::Fresh | PreDownloadSlotState::ReadyForRecovery { .. }) => {
            let expected_key = match slot {
                PreDownloadSlotState::Fresh => primary_key.clone(),
                PreDownloadSlotState::ReadyForRecovery { next_attempt } => {
                    slot_idempotency_key(candidate.product, &candidate.source_commit, next_attempt)
                }
                _ => unreachable!(),
            };
            if let Some(deadline) = pending_pre_admission_retry_cooldown(
                &hub.idempotency_scope,
                candidate,
                &expected_key,
            )
            .await?
            {
                return Ok(CandidateOutcome::RetryAfter(deadline));
            }
            // Capture `mini`'s presence snapshot before readiness checks so `WaitForMiniPresence`
            // has zero race window if `mini` changes state concurrently.
            let presence = snapshot_mini_presence(gateway);
            match check_signing_fleet_ready(
                gateway,
                database_path,
                target_agent_sha,
                inspection,
                candidate,
            )
            .await?
            {
                SigningFleetReadiness::Ready => {}
                SigningFleetReadiness::BusyNode => return Ok(CandidateOutcome::WaitForMiniNode),
                SigningFleetReadiness::BusySigning => {
                    return Ok(CandidateOutcome::WaitForMiniSigning);
                }
                SigningFleetReadiness::WaitForPresence { code, message } => {
                    tracing::info!(
                        product = candidate.product.id(),
                        commit = %candidate.source_commit,
                        run_id = candidate.run_id,
                        artifact_id = candidate.artifact_id,
                        error_code = code,
                        %message,
                        "deferring automatic macOS signing until signing node presence is ready"
                    );
                    record_audit_if_new(
                        candidate,
                        &primary_key,
                        "transient",
                        "failed",
                        Some(code),
                        Some(&message),
                        None,
                        None,
                    )
                    .await?;
                    return Ok(CandidateOutcome::WaitForMiniPresence(presence));
                }
                SigningFleetReadiness::NotConfigured { code, message } => {
                    tracing::info!(
                        product = candidate.product.id(),
                        commit = %candidate.source_commit,
                        run_id = candidate.run_id,
                        artifact_id = candidate.artifact_id,
                        error_code = code,
                        %message,
                        "deferring automatic macOS signing: approved signing node not configured"
                    );
                    record_audit_if_new(
                        candidate,
                        &primary_key,
                        "transient",
                        "failed",
                        Some(code),
                        Some(&message),
                        None,
                        None,
                    )
                    .await?;
                    return Ok(CandidateOutcome::Done);
                }
            }
            expected_key
        }
        PreDownloadSlotState::VerifyExisting => {
            // Existing succeeded or terminally failed slot: download and verify locally so
            // replays and changed-bytes conflict checks work even if `mini` is offline.
            primary_key.clone()
        }
    };

    let storage_root = match retention_storage_root(database_path) {
        Ok(root) => root,
        Err(err) => {
            record_sign_error(candidate, &primary_key, None, None, &err).await?;
            return Ok(CandidateOutcome::Done);
        }
    };
    let staging_root = match staging_storage_root(database_path) {
        Ok(root) => root,
        Err(err) => {
            record_sign_error(candidate, &primary_key, None, None, &err).await?;
            return Ok(CandidateOutcome::Done);
        }
    };

    let prep_result = tokio::task::spawn_blocking({
        let storage_root = storage_root.clone();
        let staging_root = staging_root.clone();
        move || {
            ensure_protected_private_dir(&storage_root)?;
            ensure_protected_private_dir(&staging_root)?;
            Ok::<_, SignError>(())
        }
    })
    .await
    .map_err(|err| laravel::Error::msg(format!("prepare private signing dirs: {err}")))?;
    if let Err(err) = prep_result {
        if let Some(outcome) = handle_pre_admission_retryable(
            &hub.idempotency_scope,
            candidate,
            &active_pre_admission_key,
            None,
            None,
            &err,
            recovery,
        )
        .await?
        {
            return Ok(outcome);
        }
        record_sign_error(candidate, &primary_key, None, None, &err).await?;
        return Ok(CandidateOutcome::Done);
    }

    let downloaded = match download_zip(candidate, &staging_root).await {
        Ok(zip) => zip,
        Err(ArtifactDownloadError::Unavailable(msg)) => {
            tracing::warn!(
                product = candidate.product.id(),
                commit = %candidate.source_commit,
                artifact_id = candidate.artifact_id,
                %msg,
                "transient failure downloading verified CI signing artifact"
            );
            record_audit_if_new(
                candidate,
                &primary_key,
                "transient",
                "failed",
                Some("macos_signing.input_unavailable"),
                Some(&msg),
                None,
                None,
            )
            .await?;
            return Ok(CandidateOutcome::RetryAfter(
                Instant::now() + recovery.delay_for_retry(1),
            ));
        }
        Err(ArtifactDownloadError::Integrity { code, message }) => {
            tracing::warn!(
                product = candidate.product.id(),
                commit = %candidate.source_commit,
                artifact_id = candidate.artifact_id,
                error_code = code,
                %message,
                "refused verified CI signing artifact on download integrity check"
            );
            record_audit_if_new(
                candidate,
                &primary_key,
                "failed",
                "failed",
                Some(code),
                Some(&message),
                None,
                None,
            )
            .await?;
            return Ok(CandidateOutcome::Done);
        }
    };

    let outer_path = downloaded.file.path().to_path_buf();
    let candidate_owned = candidate.clone();
    let expected_cef_owned = expected_cef;
    let bound = tokio::task::spawn_blocking(move || {
        extract_and_bind_artifact_zip(&candidate_owned, &outer_path, expected_cef_owned.as_ref())
    })
    .await
    .map_err(|err| laravel::Error::msg(format!("extract outer signing artifact: {err}")))?;
    // Drop the outer ZIP temp file promptly once extraction finishes.
    drop(downloaded);

    let bound = match bound {
        Ok(bound) => bound,
        Err(err) => {
            record_sign_error(candidate, &primary_key, None, None, &err).await?;
            return Ok(CandidateOutcome::Done);
        }
    };

    let release_version = bound.artifact.release_version().map(str::to_owned);
    let signed_cef_runtime = bound.artifact.signed_cef_runtime().cloned();
    let input_sha256 = bound.input_sha256.clone();
    let input_bytes = bound.input_bytes;

    let (attempt, key) =
        match resolve_signing_slot(&hub.idempotency_scope, candidate, &bound, recovery).await? {
            ResolvedSlot::UseKey { attempt, key } => (attempt, key),
            ResolvedSlot::InProgress => return Ok(CandidateOutcome::WaitForMiniSigning),
            ResolvedSlot::Conflict {
                conflicting_key,
                message,
            } => {
                let err = SignError::IdempotencyConflict(message);
                record_sign_error(
                    candidate,
                    &conflicting_key,
                    Some((&input_sha256, input_bytes)),
                    release_version.as_deref(),
                    &err,
                )
                .await?;
                return Ok(CandidateOutcome::Done);
            }
            ResolvedSlot::CoolingDown {
                last_attempt,
                last_key,
                last_operation_id,
                error_code: code,
                next_retry_at,
                deadline,
            } => {
                record_recoverable_if_new(
                    candidate,
                    &last_key,
                    last_attempt,
                    recovery.max_recovery_attempts,
                    last_operation_id,
                    &code,
                    &format!(
                        "waiting until {} to retry after {code} on {SIGNING_HOST}",
                        next_retry_at.to_rfc3339()
                    ),
                    next_retry_at,
                    Some((&input_sha256, input_bytes)),
                    release_version.as_deref(),
                )
                .await?;
                return Ok(CandidateOutcome::RetryAfter(deadline));
            }
            ResolvedSlot::BudgetExhausted {
                last_key,
                last_operation_id,
                error_code: code,
            } => {
                record_recovery_exhausted(
                    candidate,
                    &last_key,
                    recovery.max_recovery_attempts,
                    last_operation_id,
                    &code,
                    Some((&input_sha256, input_bytes)),
                    release_version.as_deref(),
                )
                .await?;
                return Ok(CandidateOutcome::Done);
            }
        };

    // Fence against concurrent disable, pause, or Gateway self-update right before Hub dispatch.
    if !gate_open().await? {
        return Ok(CandidateOutcome::Done);
    }

    let sign_request = match SignArtifactRequest::new(bound.artifact, key.clone()) {
        Ok(req) => req,
        Err(err) => {
            record_sign_error(
                candidate,
                &key,
                Some((&input_sha256, input_bytes)),
                release_version.as_deref(),
                &err,
            )
            .await?;
            return Ok(CandidateOutcome::Done);
        }
    };

    match sign_artifact_retained_with_timeouts(
        gateway,
        &hub,
        sign_request,
        std::io::Cursor::new(bound.payload_bytes),
        &storage_root,
        timeouts,
    )
    .await
    {
        Ok(retained) => {
            record_retained_success(
                candidate,
                &key,
                &input_sha256,
                input_bytes,
                release_version.as_deref(),
                &retained,
            )
            .await?;
            if let Some((artifact_key, archive_filename)) =
                crate::gateway_release::release_storage::product_artifact(
                    candidate.product,
                    &candidate.source_commit,
                )
            {
                let mut metadata = json!({
                    "product": candidate.product.id(),
                    "source_commit": candidate.source_commit,
                    "release_version": release_version,
                    "run_id": candidate.run_id,
                    "run_attempt": candidate.run_attempt,
                });
                if let Some(cef) = signed_cef_runtime.as_ref()
                    && let Some(map) = metadata.as_object_mut()
                {
                    map.insert("signed_cef_runtime".into(), json!(cef));
                }
                if let Some(binary) = retained.signed.binary_receipt()
                    && let Some(map) = metadata.as_object_mut()
                {
                    map.insert("binary_sha256".into(), json!(binary.binary_sha256.as_str()));
                    map.insert("binary_bytes".into(), json!(binary.binary_bytes));
                }
                crate::gateway_release::release_storage::publish_and_prune_after_signing(
                    &storage_root,
                    artifact_key,
                    &candidate.source_commit,
                    &archive_filename,
                    &retained.retained.artifact,
                    retained.signed.sha256().as_str(),
                    retained.signed.bytes(),
                    retained.signed.operation.id,
                    metadata,
                )
                .await;
            }
            if matches!(
                candidate.product,
                SigningProduct::AgentStation
                    | SigningProduct::Commander
                    | SigningProduct::OrbitApp
                    | SigningProduct::Annotator
            ) {
                crate::gateway_release::app_delivery::spawn_reconcile(
                    gateway.clone(),
                    Some(storage_root.clone()),
                );
            }
            if candidate.product == SigningProduct::DarwinTechnician {
                Ok(CandidateOutcome::DarwinTechnicianReady)
            } else {
                Ok(CandidateOutcome::Done)
            }
        }
        Err(SignError::Busy(_)) => Ok(CandidateOutcome::WaitForMiniSigning),
        Err(SignError::InProgress { .. }) => Ok(CandidateOutcome::WaitForMiniSigning),
        Err(err @ SignError::NodeUnavailable { .. }) => {
            let presence = snapshot_mini_presence(gateway);
            record_audit_if_new(
                candidate,
                &key,
                "transient",
                "failed",
                Some(err.code()),
                Some(&err.to_string()),
                Some((&input_sha256, input_bytes)),
                release_version.as_deref(),
            )
            .await?;
            Ok(CandidateOutcome::WaitForMiniPresence(presence))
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
                tracing::warn!(
                    product = candidate.product.id(),
                    commit = %candidate.source_commit,
                    run_id = candidate.run_id,
                    artifact_id = candidate.artifact_id,
                    operation_id = %operation.id,
                    error_code = %code,
                    attempt,
                    next_attempt,
                    max_recovery_attempts = recovery.max_recovery_attempts,
                    next_retry_at = %next_retry_at.to_rfc3339(),
                    %message,
                    "pre-signing host refusal on mini; scheduling bounded automatic recovery retry"
                );
                record_recoverable_if_new(
                    candidate,
                    &key,
                    attempt,
                    recovery.max_recovery_attempts,
                    operation.id,
                    &code,
                    &message,
                    next_retry_at,
                    Some((&input_sha256, input_bytes)),
                    release_version.as_deref(),
                )
                .await?;
                Ok(CandidateOutcome::RetryAfter(Instant::now() + remaining))
            } else {
                record_recovery_exhausted(
                    candidate,
                    &key,
                    recovery.max_recovery_attempts,
                    operation.id,
                    &code,
                    Some((&input_sha256, input_bytes)),
                    release_version.as_deref(),
                )
                .await?;
                Ok(CandidateOutcome::Done)
            }
        }
        Err(err) => {
            if let Some(outcome) = handle_pre_admission_retryable(
                &hub.idempotency_scope,
                candidate,
                &key,
                Some((&input_sha256, input_bytes)),
                release_version.as_deref(),
                &err,
                recovery,
            )
            .await?
            {
                return Ok(outcome);
            }
            record_sign_error(
                candidate,
                &key,
                Some((&input_sha256, input_bytes)),
                release_version.as_deref(),
                &err,
            )
            .await?;
            Ok(CandidateOutcome::Done)
        }
    }
}

async fn pending_pre_admission_retry_cooldown(
    caller_scope: &str,
    candidate: &VerifiedCiSigningInput,
    key: &str,
) -> db::Result<Option<Instant>> {
    if idb::find(caller_scope, action::MACOS_APP_SIGN, key)
        .await?
        .is_some()
    {
        return Ok(None);
    }
    let target_id = format!("{}:{}", candidate.product.id(), candidate.source_commit);
    let next_retry_raw: Option<String> = db::sql(
        "SELECT json_extract(properties, '$.next_retry_at')
         FROM activities
         WHERE command = ?1
           AND target_type = 'macos_signing'
           AND target_id = ?2
           AND json_extract(properties, '$.run_id') = ?3
           AND json_extract(properties, '$.run_attempt') = ?4
           AND json_extract(properties, '$.artifact_id') = ?5
           AND json_extract(properties, '$.artifact_digest_sha256') = ?6
           AND json_extract(properties, '$.idempotency_key') = ?7
           AND json_extract(properties, '$.outcome') = 'recoverable'
           AND coalesce(json_extract(properties, '$.pre_admission'), 0) = 1
         ORDER BY id DESC
         LIMIT 1",
    )?
    .bind(AUDIT_COMMAND)
    .bind(&target_id)
    .bind(candidate.run_id)
    .bind(i64::from(candidate.run_attempt))
    .bind(candidate.artifact_id)
    .bind(candidate.artifact_digest_sha256.as_str())
    .bind(key)
    .scalar()
    .await?;

    let Some(next_retry_raw) = next_retry_raw else {
        return Ok(None);
    };
    let Ok(next_retry_at) = DateTime::parse_from_rfc3339(&next_retry_raw) else {
        return Ok(None);
    };
    let next_retry_at = next_retry_at.with_timezone(&Utc);
    let now = Utc::now();
    if now < next_retry_at {
        let remaining = (next_retry_at - now)
            .to_std()
            .unwrap_or(Duration::from_millis(1));
        return Ok(Some(Instant::now() + remaining));
    }
    Ok(None)
}

async fn handle_pre_admission_retryable(
    caller_scope: &str,
    candidate: &VerifiedCiSigningInput,
    key: &str,
    input: Option<(&Sha256Hex, u64)>,
    release_version: Option<&str>,
    err: &SignError,
    recovery: RecoveryPolicy,
) -> db::Result<Option<CandidateOutcome>> {
    if !is_retryable_pre_admission_error(err) {
        return Ok(None);
    }
    // Never retry if a keyed Operation was already admitted into SQLite — post-admission or
    // ambiguous failures (including timeouts or lost replies) MUST stay strictly terminal.
    if idb::find(caller_scope, action::MACOS_APP_SIGN, key)
        .await?
        .is_some()
    {
        return Ok(None);
    }

    let target_id = format!("{}:{}", candidate.product.id(), candidate.source_commit);
    let prior_attempts: i64 = db::sql(
        "SELECT count(*)
         FROM activities
         WHERE command = ?1
           AND target_type = 'macos_signing'
           AND target_id = ?2
           AND json_extract(properties, '$.run_id') = ?3
           AND json_extract(properties, '$.run_attempt') = ?4
           AND json_extract(properties, '$.artifact_id') = ?5
           AND json_extract(properties, '$.artifact_digest_sha256') = ?6
           AND json_extract(properties, '$.idempotency_key') = ?7
           AND json_extract(properties, '$.outcome') = 'recoverable'
           AND coalesce(json_extract(properties, '$.pre_admission'), 0) = 1",
    )?
    .bind(AUDIT_COMMAND)
    .bind(&target_id)
    .bind(candidate.run_id)
    .bind(i64::from(candidate.run_attempt))
    .bind(candidate.artifact_id)
    .bind(candidate.artifact_digest_sha256.as_str())
    .bind(key)
    .scalar()
    .await?
    .unwrap_or(0);

    let retry_number = u32::try_from(prior_attempts.max(0))
        .unwrap_or(u32::MAX)
        .saturating_add(1);
    let msg = orbit_redact::redact_credentials(&err.to_string());

    if retry_number <= recovery.max_recovery_attempts {
        let delay = recovery.delay_for_retry(retry_number);
        let next_retry_at = Utc::now() + chrono_duration(delay);
        tracing::warn!(
            product = candidate.product.id(),
            commit = %candidate.source_commit,
            run_id = candidate.run_id,
            run_attempt = candidate.run_attempt,
            artifact_id = candidate.artifact_id,
            idempotency_key = key,
            error_code = err.code(),
            attempt = retry_number,
            max_recovery_attempts = recovery.max_recovery_attempts,
            next_retry_at = %next_retry_at.to_rfc3339(),
            %msg,
            "pre-admission transient signing failure before keyed Operation; scheduling bounded retry with identical key"
        );
        let mut props =
            ci_evidence_properties(candidate, key, "recoverable", input, release_version);
        if let Some(map) = props.as_object_mut() {
            map.insert("pre_admission".into(), Value::Bool(true));
            map.insert("attempt".into(), Value::Number(retry_number.into()));
            map.insert(
                "max_recovery_attempts".into(),
                Value::Number(recovery.max_recovery_attempts.into()),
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
            http_status: Some(err.http_status().as_u16()),
            error_code: Some(err.code().to_owned()),
            message: Some(msg),
            caller_node: None,
            caller_ip: None,
            target_node: Some(SIGNING_HOST.into()),
            target_type: Some("macos_signing".into()),
            target_id: Some(target_id),
            operation_id: None,
            duration_ms: 0,
            properties: props,
            created_at: Utc::now(),
        })
        .await?;
        return Ok(Some(CandidateOutcome::RetryAfter(Instant::now() + delay)));
    }

    tracing::error!(
        product = candidate.product.id(),
        commit = %candidate.source_commit,
        run_id = candidate.run_id,
        run_attempt = candidate.run_attempt,
        artifact_id = candidate.artifact_id,
        idempotency_key = key,
        error_code = err.code(),
        max_recovery_attempts = recovery.max_recovery_attempts,
        %msg,
        "pre-admission transient signing retry budget exhausted"
    );
    let mut props = ci_evidence_properties(candidate, key, "failed", input, release_version);
    if let Some(map) = props.as_object_mut() {
        map.insert("pre_admission".into(), Value::Bool(true));
        map.insert("recovery_exhausted".into(), Value::Bool(true));
        map.insert(
            "max_recovery_attempts".into(),
            Value::Number(recovery.max_recovery_attempts.into()),
        );
    }
    activities::insert(&NewActivity {
        request_id: Uuid::new_v4().to_string(),
        command: AUDIT_COMMAND.into(),
        method: "SYSTEM".into(),
        path: AUDIT_PATH.into(),
        status: "failed",
        http_status: Some(err.http_status().as_u16()),
        error_code: Some(err.code().to_owned()),
        message: Some(msg),
        caller_node: None,
        caller_ip: None,
        target_node: Some(SIGNING_HOST.into()),
        target_type: Some("macos_signing".into()),
        target_id: Some(target_id),
        operation_id: None,
        duration_ms: 0,
        properties: props,
        created_at: Utc::now(),
    })
    .await?;
    Ok(Some(CandidateOutcome::Done))
}

async fn already_handled_exact_artifact(
    caller_scope: &str,
    candidate: &VerifiedCiSigningInput,
) -> db::Result<bool> {
    let target_id = format!("{}:{}", candidate.product.id(), candidate.source_commit);
    let row = db::sql(
        "SELECT json_extract(properties, '$.outcome'),
                json_extract(properties, '$.idempotency_key'),
                operation_id,
                error_code,
                coalesce(json_extract(properties, '$.recovery_exhausted'), 0)
         FROM activities
         WHERE command = ?1
           AND target_type = 'macos_signing'
           AND target_id = ?2
           AND json_extract(properties, '$.run_id') = ?3
           AND json_extract(properties, '$.run_attempt') = ?4
           AND json_extract(properties, '$.artifact_id') = ?5
           AND json_extract(properties, '$.artifact_digest_sha256') = ?6
           AND json_extract(properties, '$.outcome') IN ('signed', 'replayed', 'conflict', 'failed')
         ORDER BY id DESC
         LIMIT 1",
    )?
    .bind(AUDIT_COMMAND)
    .bind(&target_id)
    .bind(candidate.run_id)
    .bind(i64::from(candidate.run_attempt))
    .bind(candidate.artifact_id)
    .bind(candidate.artifact_digest_sha256.as_str())
    .select_one()
    .await?;

    let Some(row) = row else {
        return Ok(false);
    };
    let outcome: Option<String> = row.try_get(0)?;
    let recorded_key: Option<String> = row.try_get(1)?;
    let operation_id: Option<String> = row.try_get(2)?;
    let err_code: Option<String> = row.try_get(3)?;
    let recovery_exhausted: i64 = row.try_get(4)?;
    let Some(outcome) = outcome else {
        return Ok(false);
    };

    if matches!(outcome.as_str(), "signed" | "replayed") {
        let Some(key) = recorded_key else {
            return Ok(false);
        };
        let Some(rec) = idb::find(caller_scope, action::MACOS_APP_SIGN, &key).await? else {
            return Ok(false);
        };
        let Some(op) = db::get_operation(rec.operation_id).await? else {
            return Ok(false);
        };
        return Ok(op.status == Status::Succeeded);
    }

    // Do NOT treat a pre-admission transient failure (no keyed Operation recorded yet and retry
    // budget not exhausted) as permanently handled.
    if outcome == "failed"
        && operation_id.is_none()
        && recovery_exhausted == 0
        && is_retryable_pre_admission_code(err_code.as_deref())
    {
        if let Some(key) = recorded_key.as_deref()
            && idb::find(caller_scope, action::MACOS_APP_SIGN, key)
                .await?
                .is_some()
        {
            return Ok(true);
        }
        return Ok(false);
    }

    Ok(true)
}

async fn record_rejection_if_new(
    product: SigningProduct,
    error: &SigningVerificationError,
) -> db::Result<()> {
    let target_id = format!(
        "{}:{}",
        product.id(),
        error.source_commit.as_deref().unwrap_or("unknown")
    );
    let existing: Option<i64> = db::sql(
        "SELECT 1 FROM activities
         WHERE command = ?1
           AND target_type = 'macos_signing'
           AND target_id = ?2
           AND error_code = ?3
           AND coalesce(json_extract(properties, '$.run_id'), -1) = ?4
           AND coalesce(json_extract(properties, '$.run_attempt'), -1) = ?5
           AND coalesce(json_extract(properties, '$.artifact_id'), -1) = ?6
           AND json_extract(properties, '$.outcome') = 'rejected'
         LIMIT 1",
    )?
    .bind(AUDIT_COMMAND)
    .bind(&target_id)
    .bind(error.code)
    .bind(error.run_id.unwrap_or(-1))
    .bind(error.run_attempt.map(i64::from).unwrap_or(-1))
    .bind(error.artifact_id.unwrap_or(-1))
    .scalar()
    .await?;
    if existing.is_some() {
        return Ok(());
    }

    tracing::warn!(
        product = product.id(),
        commit = error.source_commit.as_deref().unwrap_or("unknown"),
        run_id = error.run_id,
        run_attempt = error.run_attempt,
        artifact_id = error.artifact_id,
        error_code = error.code,
        message = %error.message,
        "rejected CI signing candidate during provenance verification"
    );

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
        target_node: Some(SIGNING_HOST.into()),
        target_type: Some("macos_signing".into()),
        target_id: Some(target_id),
        operation_id: None,
        duration_ms: 0,
        properties: json!({
            "product": product.id(),
            "source_commit": error.source_commit,
            "run_id": error.run_id,
            "run_attempt": error.run_attempt,
            "artifact_id": error.artifact_id,
            "outcome": "rejected",
        }),
        created_at: Utc::now(),
    })
    .await?;
    Ok(())
}

async fn record_retained_success(
    candidate: &VerifiedCiSigningInput,
    key: &str,
    input_sha256: &Sha256Hex,
    input_bytes: u64,
    release_version: Option<&str>,
    retained: &RetainedSignedArtifact,
) -> db::Result<()> {
    let outcome = match retained.outcome {
        RetainedOutcome::Signed => "signed",
        RetainedOutcome::Replayed => "replayed",
    };
    let target_id = format!("{}:{}", candidate.product.id(), candidate.source_commit);
    tracing::info!(
        product = candidate.product.id(),
        commit = %candidate.source_commit,
        run_id = candidate.run_id,
        run_attempt = candidate.run_attempt,
        artifact_id = candidate.artifact_id,
        operation_id = %retained.signed.operation.id,
        outcome,
        signed_sha256 = %retained.signed.sha256(),
        signed_bytes = retained.signed.bytes(),
        "completed automatic Hub macOS signing"
    );

    let mut props = ci_evidence_properties(
        candidate,
        key,
        outcome,
        Some((input_sha256, input_bytes)),
        release_version,
    );
    if let Some(map) = props.as_object_mut() {
        map.insert(
            "signed_sha256".into(),
            Value::String(retained.signed.sha256().as_str().to_owned()),
        );
        map.insert(
            "signed_bytes".into(),
            Value::Number(retained.signed.bytes().into()),
        );
        map.insert(
            "retained_dir".into(),
            Value::String(retained.retained.directory.to_string_lossy().into_owned()),
        );
        map.insert(
            "retained_artifact".into(),
            Value::String(retained.retained.artifact.to_string_lossy().into_owned()),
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
        target_node: Some(SIGNING_HOST.into()),
        target_type: Some("macos_signing".into()),
        target_id: Some(target_id),
        operation_id: Some(retained.signed.operation.id.to_string()),
        duration_ms: 0,
        properties: props,
        created_at: Utc::now(),
    })
    .await?;
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "records truthful recoverable environmental refusal with exact retry schedule"
)]
async fn record_recoverable_if_new(
    candidate: &VerifiedCiSigningInput,
    key: &str,
    attempt: u32,
    max_recovery_attempts: u32,
    operation_id: Uuid,
    code: &str,
    message: &str,
    next_retry_at: DateTime<Utc>,
    input: Option<(&Sha256Hex, u64)>,
    release_version: Option<&str>,
) -> db::Result<()> {
    let target_id = format!("{}:{}", candidate.product.id(), candidate.source_commit);
    let op_str = operation_id.to_string();
    let existing: Option<i64> = db::sql(
        "SELECT 1 FROM activities
         WHERE command = ?1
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

    let mut props = ci_evidence_properties(candidate, key, "recoverable", input, release_version);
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
        target_node: Some(SIGNING_HOST.into()),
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
    candidate: &VerifiedCiSigningInput,
    key: &str,
    max_recovery_attempts: u32,
    operation_id: Uuid,
    code: &str,
    input: Option<(&Sha256Hex, u64)>,
    release_version: Option<&str>,
) -> db::Result<()> {
    let target_id = format!("{}:{}", candidate.product.id(), candidate.source_commit);
    let msg = format!(
        "exhausted {max_recovery_attempts} automatic signing recovery retries on {SIGNING_HOST} after {code}; log into {SIGNING_HOST} and unlock the Developer ID keychain before the next release"
    );
    tracing::error!(
        product = candidate.product.id(),
        commit = %candidate.source_commit,
        run_id = candidate.run_id,
        artifact_id = candidate.artifact_id,
        operation_id = %operation_id,
        error_code = code,
        max_recovery_attempts,
        %msg,
        "automatic Hub macOS signing recovery budget exhausted"
    );

    let mut props = ci_evidence_properties(candidate, key, "failed", input, release_version);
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
        target_node: Some(SIGNING_HOST.into()),
        target_type: Some("macos_signing".into()),
        target_id: Some(target_id),
        operation_id: Some(operation_id.to_string()),
        duration_ms: 0,
        properties: props,
        created_at: Utc::now(),
    })
    .await?;
    Ok(())
}

async fn record_sign_error(
    candidate: &VerifiedCiSigningInput,
    key: &str,
    input: Option<(&Sha256Hex, u64)>,
    release_version: Option<&str>,
    err: &SignError,
) -> db::Result<()> {
    let outcome = if matches!(err, SignError::IdempotencyConflict(_)) {
        "conflict"
    } else {
        "failed"
    };
    let op_id = match err {
        SignError::OperationFailed { operation, .. }
        | SignError::ArtifactNotRetained { operation, .. }
        | SignError::BinaryArtifactNotRetained { operation, .. } => Some(operation.id),
        SignError::InProgress { operation_id, .. } => *operation_id,
        _ => None,
    };
    let msg = orbit_redact::redact_credentials(&err.to_string());
    tracing::warn!(
        product = candidate.product.id(),
        commit = %candidate.source_commit,
        run_id = candidate.run_id,
        run_attempt = candidate.run_attempt,
        artifact_id = candidate.artifact_id,
        error_code = err.code(),
        outcome,
        %msg,
        "automatic Hub macOS signing failed or refused"
    );

    let target_id = format!("{}:{}", candidate.product.id(), candidate.source_commit);
    activities::insert(&NewActivity {
        request_id: Uuid::new_v4().to_string(),
        command: AUDIT_COMMAND.into(),
        method: "SYSTEM".into(),
        path: AUDIT_PATH.into(),
        status: "failed",
        http_status: Some(err.http_status().as_u16()),
        error_code: Some(err.code().to_owned()),
        message: Some(msg),
        caller_node: None,
        caller_ip: None,
        target_node: Some(SIGNING_HOST.into()),
        target_type: Some("macos_signing".into()),
        target_id: Some(target_id),
        operation_id: op_id.map(|id| id.to_string()),
        duration_ms: 0,
        properties: ci_evidence_properties(candidate, key, outcome, input, release_version),
        created_at: Utc::now(),
    })
    .await?;
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal audit deduplication helper for CI signing evidence"
)]
async fn record_audit_if_new(
    candidate: &VerifiedCiSigningInput,
    key: &str,
    outcome: &'static str,
    status: &'static str,
    error_code: Option<&str>,
    message: Option<&str>,
    input: Option<(&Sha256Hex, u64)>,
    release_version: Option<&str>,
) -> db::Result<()> {
    let target_id = format!("{}:{}", candidate.product.id(), candidate.source_commit);
    let existing: Option<i64> = db::sql(
        "SELECT 1 FROM activities
         WHERE command = ?1
           AND target_type = 'macos_signing'
           AND target_id = ?2
           AND coalesce(error_code, '') = ?3
           AND json_extract(properties, '$.run_id') = ?4
           AND json_extract(properties, '$.run_attempt') = ?5
           AND json_extract(properties, '$.artifact_id') = ?6
           AND json_extract(properties, '$.outcome') = ?7
         LIMIT 1",
    )?
    .bind(AUDIT_COMMAND)
    .bind(&target_id)
    .bind(error_code.unwrap_or(""))
    .bind(candidate.run_id)
    .bind(i64::from(candidate.run_attempt))
    .bind(candidate.artifact_id)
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
        target_node: Some(SIGNING_HOST.into()),
        target_type: Some("macos_signing".into()),
        target_id: Some(target_id),
        operation_id: None,
        duration_ms: 0,
        properties: ci_evidence_properties(candidate, key, outcome, input, release_version),
        created_at: Utc::now(),
    })
    .await?;
    Ok(())
}

fn ci_evidence_properties(
    candidate: &VerifiedCiSigningInput,
    key: &str,
    outcome: &str,
    input: Option<(&Sha256Hex, u64)>,
    release_version: Option<&str>,
) -> Value {
    json!({
        "product": candidate.product.id(),
        "repository": candidate.repository,
        "repository_id": candidate.repository_id,
        "source_commit": candidate.source_commit,
        "release_version": release_version,
        "idempotency_key": key,
        "workflow_path": candidate.workflow_path,
        "run_id": candidate.run_id,
        "run_number": candidate.run_number,
        "run_attempt": candidate.run_attempt,
        "producer_job_id": candidate.producer_job_id,
        "producer_job_name": candidate.producer_job_name,
        "attest_job_id": candidate.attest_job_id,
        "attest_job_name": candidate.attest_job_name,
        "verify_job_id": candidate.verify_job_id,
        "verify_job_name": candidate.verify_job_name,
        "checks_verdict_job_id": candidate.checks_verdict_job_id,
        "required_checks_job_id": candidate.required_checks_job_id,
        "artifact_id": candidate.artifact_id,
        "artifact_name": candidate.artifact_name,
        "artifact_size_bytes": candidate.artifact_size_bytes,
        "artifact_digest_sha256": candidate.artifact_digest_sha256.as_str(),
        "input_sha256": input.map(|(sha, _)| sha.as_str()),
        "input_bytes": input.map(|(_, bytes)| bytes),
        "outcome": outcome,
    })
}

#[cfg(test)]
#[path = "auto_tests.rs"]
mod tests;
