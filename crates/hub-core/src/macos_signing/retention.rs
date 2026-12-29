//! Fail-closed, owner-only durable retention for verified Hub-signed macOS release artifacts.
//!
//! Persists the verified signed output, its `.sha256` sidecar, and an authenticated
//! [`RetainedBinding`] JSON record under `<storage_root>/<operation_id>/` **before** the Hub
//! settles the signing Operation as `succeeded`. All path segments inside `storage_root` are
//! derived strictly from the Hub-generated [`Uuid`] and static policy constants — never from
//! untrusted caller parameters.
//!
//! Every directory and file open inside `storage_root` uses `openat(..., O_NOFOLLOW)` with
//! descriptor-level `fstat` checks enforcing owner-only permissions (`0700` dirs, `0600` regular
//! single-link files) and current effective UID ownership. Publishing uses atomic non-overwriting
//! directory rename (`renameat2(..., RENAME_NOREPLACE)` on Linux) and refuses to overwrite changed
//! bytes.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{CStr, CString};
use std::fs::{DirBuilder, File};
use std::io::{self, Read as _, Write as _};
use std::os::fd::{AsFd as _, AsRawFd as _, BorrowedFd, FromRawFd as _, OwnedFd};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};

use data_encoding::HEXLOWER;
use orbit_proto::macos_signing::{
    APP_RECEIPT_FIELDS, BINARY_RECEIPT_FIELDS, CHROMIUM_RECEIPT_FIELDS,
    CONN_MAC_APP_RECEIPT_FIELDS, SIGNED_CEF_RUNTIME_BINDING_FIELDS, Sha256Hex, SignReceipt,
    SignedCefRuntimeBinding, is_valid_target_id,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use uuid::Uuid;

use super::{ArchiveFormat, SignError, error_code};
use crate::api::constant_time_eq;
use crate::release_storage::ArtifactKey;

/// Current schema version for persisted [`RetainedBinding`] records.
pub(super) const BINDING_SCHEMA_VERSION: u32 = 1;

/// Fixed filename for the authenticated binding and receipt metadata inside `<storage_root>/<op_id>/`.
pub(super) const BINDING_FILENAME: &str = "binding.json";

/// Upper bound on `binding.json` size when reading back from disk (64 KiB).
const MAX_BINDING_BYTES: u64 = 64 * 1024;

/// Upper bound on `<artifact>.sha256` sidecar size when reading back from disk (512 bytes).
const MAX_CHECKSUM_BYTES: u64 = 512;

/// Validated target identifier stored inside [`RetainedBinding`].
///
/// Accepts any valid [`is_valid_target_id`] string (`^[a-z0-9][a-z0-9._-]{0,63}$`, disallowing
/// `..`), preserving byte-identical serialization for legacy kebab-case targets while supporting
/// arbitrary config-driven pipeline targets.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub(super) struct RetainedTarget(String);

impl RetainedTarget {
    pub(super) fn parse(raw: impl Into<String>) -> Result<Self, String> {
        let s = raw.into();
        if !is_valid_target_id(&s) {
            return Err(format!(
                "invalid retained signing target {s:?} (must match ^[a-z0-9][a-z0-9._-]{{0,63}}$ without '..')"
            ));
        }
        Ok(Self(s))
    }

    #[must_use]
    pub(super) fn as_str(&self) -> &str {
        &self.0
    }

    #[must_use]
    pub(super) fn conn_server() -> Self {
        Self("agent-station".to_owned())
    }

    #[must_use]
    pub(super) fn conn_mac() -> Self {
        Self("commander".to_owned())
    }

    #[must_use]
    pub(super) fn orbit_app() -> Self {
        Self("orbit-app".to_owned())
    }

    #[must_use]
    pub(super) fn remote_control() -> Self {
        Self("remote-control".to_owned())
    }

    #[must_use]
    pub(super) fn darwin_agent() -> Self {
        Self("darwin-technician".to_owned())
    }

    #[must_use]
    pub(super) fn chromium_cef_arm64() -> Self {
        Self("chromium-cef-arm64".to_owned())
    }
}

impl<'de> Deserialize<'de> for RetainedTarget {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(raw).map_err(serde::de::Error::custom)
    }
}

/// Paths to the immutable owner-only files persisted in the Hub private storage root for one
/// settled signing Operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetainedArtifactPaths {
    /// Owner-only (`0700`) per-operation directory (`<storage_root>/<operation_id>`).
    pub directory: PathBuf,
    /// Owner-only (`0600`) verified signed archive file (`signed.zip` or `signed.tar.gz`).
    pub artifact: PathBuf,
    /// Owner-only (`0600`) SHA-256 sidecar (`<sha256>  <artifact_filename>\n`).
    pub checksum: PathBuf,
    /// Owner-only (`0600`) authenticated binding and receipt JSON file (`binding.json`).
    pub binding: PathBuf,
}

/// Authenticated binding persisted alongside the retained signed artifact and checksum.
///
/// Rejects unknown fields so tampered or injected metadata fails closed on load.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RetainedBinding {
    pub(super) schema_version: u32,
    pub(super) operation_id: Uuid,
    pub(super) caller_scope: String,
    pub(super) idempotency_key: String,
    pub(super) fingerprint: String,
    pub(super) policy: String,
    pub(super) target: RetainedTarget,
    pub(super) repository: String,
    pub(super) release_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) cef_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) platform: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) signed_cef_runtime: Option<SignedCefRuntimeBinding>,
    pub(super) source_commit: String,
    pub(super) input_sha256: Sha256Hex,
    pub(super) input_bytes: u64,
    pub(super) artifact_filename: String,
    pub(super) receipt: SignReceipt,
}

impl RetainedBinding {
    fn receipt_sha256(&self) -> &Sha256Hex {
        match &self.receipt {
            SignReceipt::App(r) => &r.sha256,
            SignReceipt::Binary(r) => &r.sha256,
            SignReceipt::Chromium(r) => &r.sha256,
        }
    }

    fn receipt_bytes(&self) -> u64 {
        match &self.receipt {
            SignReceipt::App(r) => r.bytes,
            SignReceipt::Binary(r) => r.bytes,
            SignReceipt::Chromium(r) => r.bytes,
        }
    }

    fn checksum_filename(&self) -> String {
        format!("{}.sha256", self.artifact_filename)
    }

    fn expected_checksum_line(&self) -> String {
        format!("{}  {}\n", self.receipt_sha256(), self.artifact_filename)
    }

    fn paths_in(&self, storage_root: &Path) -> RetainedArtifactPaths {
        let directory = storage_root.join(self.operation_id.to_string());
        let artifact = directory.join(&self.artifact_filename);
        let checksum = directory.join(self.checksum_filename());
        let binding = directory.join(BINDING_FILENAME);
        RetainedArtifactPaths {
            directory,
            artifact,
            checksum,
            binding,
        }
    }

    /// Strict constant-time comparison across all security-sensitive binding fields.
    fn matches(&self, other: &Self) -> bool {
        let receipt_matches = match (&self.receipt, &other.receipt) {
            (SignReceipt::App(a), SignReceipt::App(b)) => {
                a.bundle == b.bundle
                    && a.bundle_id == b.bundle_id
                    && a.team_id == b.team_id
                    && a.signed_helpers == b.signed_helpers
                    && signed_cef_runtime_matches(
                        a.signed_cef_runtime.as_ref(),
                        b.signed_cef_runtime.as_ref(),
                    )
                    && constant_time_eq(a.sha256.as_str().as_bytes(), b.sha256.as_str().as_bytes())
                    && a.bytes == b.bytes
                    && a.output == b.output
            }
            (SignReceipt::Binary(a), SignReceipt::Binary(b)) => {
                a.binary == b.binary
                    && a.binary_name == b.binary_name
                    && a.identifier == b.identifier
                    && a.team_id == b.team_id
                    && a.source_commit == b.source_commit
                    && constant_time_eq(
                        a.binary_sha256.as_str().as_bytes(),
                        b.binary_sha256.as_str().as_bytes(),
                    )
                    && a.binary_bytes == b.binary_bytes
                    && constant_time_eq(a.sha256.as_str().as_bytes(), b.sha256.as_str().as_bytes())
                    && a.bytes == b.bytes
                    && a.output == b.output
            }
            (SignReceipt::Chromium(a), SignReceipt::Chromium(b)) => {
                a.chromium == b.chromium
                    && a.cef_version == b.cef_version
                    && a.platform == b.platform
                    && a.package_root_name == b.package_root_name
                    && a.framework_name == b.framework_name
                    && a.identifier == b.identifier
                    && a.team_id == b.team_id
                    && a.signed_identifiers == b.signed_identifiers
                    && constant_time_eq(
                        a.upstream_sha256.as_str().as_bytes(),
                        b.upstream_sha256.as_str().as_bytes(),
                    )
                    && constant_time_eq(a.sha256.as_str().as_bytes(), b.sha256.as_str().as_bytes())
                    && a.bytes == b.bytes
                    && a.output == b.output
            }
            _ => false,
        };

        self.schema_version == other.schema_version
            && self.operation_id == other.operation_id
            && constant_time_eq(self.caller_scope.as_bytes(), other.caller_scope.as_bytes())
            && constant_time_eq(
                self.idempotency_key.as_bytes(),
                other.idempotency_key.as_bytes(),
            )
            && constant_time_eq(self.fingerprint.as_bytes(), other.fingerprint.as_bytes())
            && self.policy == other.policy
            && self.target == other.target
            && self.repository == other.repository
            && self.release_version == other.release_version
            && self.cef_version == other.cef_version
            && self.platform == other.platform
            && signed_cef_runtime_matches(
                self.signed_cef_runtime.as_ref(),
                other.signed_cef_runtime.as_ref(),
            )
            && self.source_commit == other.source_commit
            && constant_time_eq(
                self.input_sha256.as_str().as_bytes(),
                other.input_sha256.as_str().as_bytes(),
            )
            && self.input_bytes == other.input_bytes
            && self.artifact_filename == other.artifact_filename
            && receipt_matches
    }
}

fn signed_cef_runtime_matches(
    a: Option<&SignedCefRuntimeBinding>,
    b: Option<&SignedCefRuntimeBinding>,
) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(a), Some(b)) => {
            a.cef_version == b.cef_version
                && a.platform == b.platform
                && constant_time_eq(
                    a.archive_sha256.as_str().as_bytes(),
                    b.archive_sha256.as_str().as_bytes(),
                )
                && a.archive_bytes == b.archive_bytes
        }
        _ => false,
    }
}

/// Validates syntactic safety of a caller-supplied Hub private storage root path.
pub(super) fn validate_storage_root_path(path: &Path) -> Result<(), SignError> {
    let raw = path.as_os_str().as_bytes();
    if !path.is_absolute() || !raw.starts_with(b"/") {
        return Err(SignError::ValidationFailed(
            "retained signing storage_root must be an absolute path".into(),
        ));
    }
    if path.file_name().is_none() {
        return Err(SignError::ValidationFailed(
            "retained signing storage_root must name a dedicated private directory".into(),
        ));
    }
    if raw.contains(&0) {
        return Err(SignError::ValidationFailed(
            "retained signing storage_root must not contain NUL bytes".into(),
        ));
    }
    // Check raw slash-delimited segments because `Path::components()` silently drops interior `.`.
    for segment in raw[1..].split(|&b| b == b'/') {
        if segment == b"." || segment == b".." {
            return Err(SignError::ValidationFailed(
                "retained signing storage_root must be a normalized path without '.' or '..'"
                    .into(),
            ));
        }
    }
    for component in path.components() {
        match component {
            Component::RootDir | Component::Normal(_) => {}
            Component::CurDir | Component::ParentDir | Component::Prefix(_) => {
                return Err(SignError::ValidationFailed(
                    "retained signing storage_root must be a normalized path without '.' or '..'"
                        .into(),
                ));
            }
        }
    }
    Ok(())
}

/// Ensures `storage_root` exists as an owner-only, non-symlink directory owned by the Hub process.
///
/// Creates the single leaf `storage_root` directory with mode `0700` when missing; refuses
/// symlinks, non-directories, foreign ownership, or group/other permissions.
pub(super) fn prepare_storage_root(storage_root: &Path) -> Result<(), SignError> {
    validate_storage_root_path(storage_root)?;
    let _fd =
        open_or_create_storage_root(storage_root).map_err(|err| SignError::TransferFailed {
            code: error_code::OUTPUT_FAILED,
            message: format!(
                "prepare retained signing storage root {}: {err}",
                storage_root.display()
            ),
        })?;
    Ok(())
}

/// Durably persists the verified signed artifact, `.sha256` sidecar, and authenticated
/// [`RetainedBinding`] into `<storage_root>/<operation_id>/` before the Hub settles success.
///
/// Refuses symlinks, non-owner-only permissions, and overwriting existing changed bytes.
pub(super) fn persist_retained(
    storage_root: &Path,
    binding: &RetainedBinding,
    archive: &[u8],
    format: ArchiveFormat,
) -> Result<RetainedArtifactPaths, String> {
    validate_storage_root_path(storage_root).map_err(|err| err.to_string())?;
    validate_single_component(&binding.artifact_filename)
        .map_err(|err| format!("invalid retained artifact filename: {err}"))?;
    let checksum_filename = binding.checksum_filename();
    validate_single_component(&checksum_filename)
        .map_err(|err| format!("invalid retained checksum filename: {err}"))?;

    // Defense-in-depth: re-verify in-memory archive matches binding/receipt before writing a byte.
    let expected_bytes = binding.receipt_bytes();
    if archive.is_empty()
        || archive.len() as u64 != expected_bytes
        || archive.len() as u64 > format.max_output_bytes()
    {
        return Err(format!(
            "signed archive byte length {} does not match receipt bytes {expected_bytes}",
            archive.len(),
        ));
    }
    if !format.matches_output_magic(archive) {
        return Err(format.invalid_output_message().into());
    }
    let actual_sha = HEXLOWER.encode(&Sha256::digest(archive));
    if !constant_time_eq(
        actual_sha.as_bytes(),
        binding.receipt_sha256().as_str().as_bytes(),
    ) {
        return Err("signed archive SHA-256 does not match receipt before retention".into());
    }

    let euid = current_euid();
    let root_fd = open_or_create_storage_root(storage_root).map_err(|err| {
        format!(
            "open retained storage root {}: {err}",
            storage_root.display()
        )
    })?;
    let op_dir_name = binding.operation_id.to_string();
    let paths = binding.paths_in(storage_root);

    // If the destination already exists, refuse to overwrite unless it already holds identical
    // authenticated verified bytes with valid owner-only security attributes.
    match open_child_dir_nofollow(root_fd.as_fd(), &op_dir_name, euid) {
        Ok(existing_fd) => {
            verify_retained_dir(existing_fd.as_fd(), binding, format, Some(archive), None)
                .map_err(|err| format!("refusing to overwrite existing retained entry: {err}"))?;
            return Ok(paths);
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => {
            return Err(format!(
                "refusing to use existing retained destination {op_dir_name}: {err}"
            ));
        }
    }

    let stage_name = format!(
        ".staging-{}-{}",
        binding.operation_id,
        Uuid::new_v4().simple()
    );
    let stage_fd = mkdir_and_open_owner_dir(root_fd.as_fd(), &stage_name, euid)
        .map_err(|err| format!("create retained staging dir: {err}"))?;
    let mut stage_guard = StageDirGuard {
        root_fd: root_fd.as_fd(),
        stage_name: Some(stage_name.clone()),
        artifact_filename: binding.artifact_filename.clone(),
        checksum_filename: checksum_filename.clone(),
    };

    write_owner_only_file_at(stage_fd.as_fd(), &binding.artifact_filename, archive)
        .map_err(|err| format!("write retained signed artifact: {err}"))?;

    let checksum_line = binding.expected_checksum_line();
    write_owner_only_file_at(
        stage_fd.as_fd(),
        &checksum_filename,
        checksum_line.as_bytes(),
    )
    .map_err(|err| format!("write retained checksum sidecar: {err}"))?;

    let binding_bytes = serde_json::to_vec_pretty(binding)
        .map_err(|err| format!("serialize retained binding: {err}"))?;
    write_owner_only_file_at(stage_fd.as_fd(), BINDING_FILENAME, &binding_bytes)
        .map_err(|err| format!("write retained binding metadata: {err}"))?;

    fsync_fd(stage_fd.as_fd()).map_err(|err| format!("fsync retained staging dir: {err}"))?;
    drop(stage_fd);

    match rename_dir_noreplace(root_fd.as_fd(), &stage_name, &op_dir_name) {
        Ok(()) => {
            stage_guard.disarm();
            fsync_fd(root_fd.as_fd())
                .map_err(|err| format!("fsync retained storage root: {err}"))?;
            Ok(paths)
        }
        Err(err)
            if matches!(
                err.raw_os_error(),
                Some(libc::EEXIST | libc::ENOTEMPTY | libc::ENOTDIR)
            ) =>
        {
            // Keep `stage_guard` armed so the unused staging dir is cleaned up on drop.
            let existing_fd = open_child_dir_nofollow(root_fd.as_fd(), &op_dir_name, euid)
                .map_err(|open_err| {
                    format!("retained destination collision for {op_dir_name}: {open_err}")
                })?;
            verify_retained_dir(existing_fd.as_fd(), binding, format, Some(archive), None)
                .map_err(|verify_err| {
                    format!("refusing to overwrite conflicting retained entry: {verify_err}")
                })?;
            Ok(paths)
        }
        Err(err) => Err(format!("publish retained signing entry: {err}")),
    }
}

/// Loads and strictly authenticates a previously persisted signed artifact from `storage_root`.
///
/// Verifies owner-only permissions, absence of symlinks/hardlinks, complete binding equality,
/// `.sha256` sidecar equality, exact byte length, archive format magic, and constant-time SHA-256
/// digest before returning the verified bytes. Fails closed on any anomaly.
///
/// `former_scope` is what a binding recorded for the same caller before nodes had identities.
pub(super) fn load_and_verify_retained(
    storage_root: &Path,
    expected: &RetainedBinding,
    format: ArchiveFormat,
    former_scope: Option<&str>,
) -> Result<(Vec<u8>, RetainedArtifactPaths), SignError> {
    validate_storage_root_path(storage_root)?;
    validate_single_component(&expected.artifact_filename).map_err(|err| {
        SignError::TransferFailed {
            code: error_code::OUTPUT_MISMATCH,
            message: format!("invalid retained artifact filename: {err}"),
        }
    })?;

    let euid = current_euid();
    let root_fd = open_existing_storage_root(storage_root, euid)?;
    let op_dir_name = expected.operation_id.to_string();
    let op_fd = match open_child_dir_nofollow(root_fd.as_fd(), &op_dir_name, euid) {
        Ok(fd) => fd,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Err(SignError::TransferFailed {
                code: error_code::OUTPUT_UNAVAILABLE,
                message: format!(
                    "retained signed artifact directory for operation {} is missing",
                    expected.operation_id
                ),
            });
        }
        Err(err) => {
            return Err(SignError::TransferFailed {
                code: error_code::OUTPUT_MISMATCH,
                message: format!(
                    "retained signed artifact directory for operation {} failed security checks: {err}",
                    expected.operation_id
                ),
            });
        }
    };

    let archive = verify_retained_dir(op_fd.as_fd(), expected, format, None, former_scope)
        .map_err(|err| match err {
            VerifyError::Unavailable(msg) => SignError::TransferFailed {
                code: error_code::OUTPUT_UNAVAILABLE,
                message: msg,
            },
            VerifyError::Tampered(msg) => SignError::TransferFailed {
                code: error_code::OUTPUT_MISMATCH,
                message: msg,
            },
        })?;

    Ok((archive, expected.paths_in(storage_root)))
}

enum VerifyError {
    Unavailable(String),
    Tampered(String),
}

impl std::fmt::Display for VerifyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unavailable(msg) | Self::Tampered(msg) => f.write_str(msg),
        }
    }
}

fn verify_retained_dir(
    dir_fd: BorrowedFd<'_>,
    expected: &RetainedBinding,
    format: ArchiveFormat,
    expected_bytes: Option<&[u8]>,
    former_scope: Option<&str>,
) -> Result<Vec<u8>, VerifyError> {
    let euid = current_euid();

    // 1. Read and authenticate `binding.json` (including nested receipt key hygiene).
    let binding_raw = read_owner_only_file_at(dir_fd, BINDING_FILENAME, euid, MAX_BINDING_BYTES)
        .map_err(|err| classify_read_error(BINDING_FILENAME, err))?;
    let mut binding_value: Value = serde_json::from_slice(&binding_raw)
        .map_err(|err| VerifyError::Tampered(format!("retained binding.json is invalid: {err}")))?;
    validate_binding_receipt_keys(&binding_value, &expected.receipt)?;
    name_recorded_target(&mut binding_value, &expected.receipt);
    if let Some(former) = former_scope
        && binding_value["caller_scope"] == *former
    {
        binding_value["caller_scope"] = expected.caller_scope.as_str().into();
    }
    let stored_binding: RetainedBinding = serde_json::from_value(binding_value)
        .map_err(|err| VerifyError::Tampered(format!("retained binding.json is invalid: {err}")))?;
    if !stored_binding.matches(expected) {
        return Err(VerifyError::Tampered(
            "retained binding.json does not match authenticated Operation and signing input".into(),
        ));
    }

    // 2. Read and verify `<artifact>.sha256` sidecar.
    let checksum_filename = expected.checksum_filename();
    let checksum_raw =
        read_owner_only_file_at(dir_fd, &checksum_filename, euid, MAX_CHECKSUM_BYTES)
            .map_err(|err| classify_read_error(&checksum_filename, err))?;
    let want_checksum = expected.expected_checksum_line();
    if !constant_time_eq(&checksum_raw, want_checksum.as_bytes()) {
        return Err(VerifyError::Tampered(format!(
            "retained checksum sidecar {checksum_filename} does not match settled receipt"
        )));
    }

    // 3. Read and cryptographically verify the signed artifact bytes.
    let want_bytes = expected.receipt_bytes();
    if want_bytes == 0 || want_bytes > format.max_output_bytes() {
        return Err(VerifyError::Tampered(format!(
            "settled receipt byte count {want_bytes} is out of bounds"
        )));
    }
    let (mut file, st) = open_owner_only_file_at(dir_fd, &expected.artifact_filename, euid)
        .map_err(|err| classify_read_error(&expected.artifact_filename, err))?;
    let file_size = u64::try_from(st.st_size).unwrap_or(0);
    if file_size != want_bytes {
        return Err(VerifyError::Tampered(format!(
            "retained artifact length {file_size} does not match expected {want_bytes} bytes"
        )));
    }
    let cap = usize::try_from(want_bytes).unwrap_or(0).min(64 * 1024);
    let mut archive = Vec::with_capacity(cap);
    let read_limit = want_bytes.saturating_add(1);
    (&mut file)
        .take(read_limit)
        .read_to_end(&mut archive)
        .map_err(|err| {
            VerifyError::Unavailable(format!(
                "read retained artifact {}: {err}",
                expected.artifact_filename
            ))
        })?;
    if archive.len() as u64 != want_bytes {
        return Err(VerifyError::Tampered(format!(
            "retained artifact byte count {} did not match expected {want_bytes} bytes",
            archive.len(),
        )));
    }
    if !format.matches_output_magic(&archive) {
        return Err(VerifyError::Tampered(
            format.invalid_output_message().into(),
        ));
    }
    let actual_sha = HEXLOWER.encode(&Sha256::digest(&archive));
    if !constant_time_eq(
        actual_sha.as_bytes(),
        expected.receipt_sha256().as_str().as_bytes(),
    ) {
        return Err(VerifyError::Tampered(format!(
            "retained artifact SHA-256 {actual_sha} did not match settled receipt {}",
            expected.receipt_sha256()
        )));
    }
    if let Some(exact_bytes) = expected_bytes
        && archive.as_slice() != exact_bytes
    {
        return Err(VerifyError::Tampered(
            "existing retained artifact bytes differ from freshly verified signed output".into(),
        ));
    }

    Ok(archive)
}

/// Gives the target in a stored binding's receipt its wire name, when it is the one `expected` names and was recorded
/// under its [`super::recorded_target_name`]. Any other name stays, and so fails the comparison with `expected`.
fn name_recorded_target(binding: &mut Value, expected: &SignReceipt) {
    let (member, target) = match expected {
        SignReceipt::App(receipt) => ("bundle", receipt.bundle.as_str()),
        SignReceipt::Binary(receipt) => ("binary", receipt.binary.as_str()),
        SignReceipt::Chromium(_) => return,
    };
    if let Some(name) = binding
        .get_mut("receipt")
        .and_then(|receipt| receipt.get_mut(member))
        && *name == *super::recorded_target_name(target)
    {
        *name = target.into();
    }
}

fn validate_binding_receipt_keys(
    binding_value: &Value,
    expected_receipt: &SignReceipt,
) -> Result<(), VerifyError> {
    let Some(receipt_map) = binding_value.get("receipt").and_then(Value::as_object) else {
        return Err(VerifyError::Tampered(
            "retained binding.json receipt must be a JSON object".into(),
        ));
    };
    let requires_cef = match expected_receipt {
        SignReceipt::App(receipt) => {
            receipt.bundle.requires_signed_cef_runtime() || receipt.signed_cef_runtime.is_some()
        }
        _ => false,
    };
    let allowed = match expected_receipt {
        SignReceipt::App(_) => {
            if requires_cef {
                CONN_MAC_APP_RECEIPT_FIELDS
            } else {
                APP_RECEIPT_FIELDS
            }
        }
        SignReceipt::Binary(_) => BINARY_RECEIPT_FIELDS,
        SignReceipt::Chromium(_) => CHROMIUM_RECEIPT_FIELDS,
    };
    for key in receipt_map.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(VerifyError::Tampered(format!(
                "retained binding.json receipt contains unexpected field {key:?}"
            )));
        }
    }
    if let SignReceipt::App(_) = expected_receipt {
        if requires_cef {
            let Some(cef_map) = receipt_map
                .get("signed_cef_runtime")
                .and_then(Value::as_object)
            else {
                return Err(VerifyError::Tampered(
                    "retained binding.json receipt.signed_cef_runtime must be a JSON object".into(),
                ));
            };
            for key in cef_map.keys() {
                if !SIGNED_CEF_RUNTIME_BINDING_FIELDS.contains(&key.as_str()) {
                    return Err(VerifyError::Tampered(format!(
                        "retained binding.json receipt.signed_cef_runtime contains unexpected field {key:?}"
                    )));
                }
            }
        } else if receipt_map.contains_key("signed_cef_runtime") {
            return Err(VerifyError::Tampered(
                "retained binding.json receipt contains disallowed signed_cef_runtime".into(),
            ));
        }
    }
    let Some(output_map) = receipt_map.get("output").and_then(Value::as_object) else {
        return Err(VerifyError::Tampered(
            "retained binding.json receipt.output must be a JSON object".into(),
        ));
    };
    for key in output_map.keys() {
        if !matches!(key.as_str(), "bucket" | "object") {
            return Err(VerifyError::Tampered(format!(
                "retained binding.json receipt.output contains unexpected field {key:?}"
            )));
        }
    }
    Ok(())
}

fn classify_read_error(filename: &str, err: io::Error) -> VerifyError {
    if err.kind() == io::ErrorKind::NotFound {
        VerifyError::Unavailable(format!("retained file {filename} is missing"))
    } else if matches!(
        err.kind(),
        io::ErrorKind::InvalidData | io::ErrorKind::PermissionDenied
    ) || matches!(err.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR))
    {
        VerifyError::Tampered(format!(
            "retained file {filename} failed integrity or security checks: {err}"
        ))
    } else {
        VerifyError::Unavailable(format!("cannot read retained file {filename}: {err}"))
    }
}

/// Removes an unpublished staging directory and its known files if an error occurs before publish.
struct StageDirGuard<'a> {
    root_fd: BorrowedFd<'a>,
    stage_name: Option<String>,
    artifact_filename: String,
    checksum_filename: String,
}

impl StageDirGuard<'_> {
    fn disarm(&mut self) {
        self.stage_name = None;
    }
}

impl Drop for StageDirGuard<'_> {
    fn drop(&mut self) {
        let Some(stage_name) = self.stage_name.take() else {
            return;
        };
        let euid = current_euid();
        if let Ok(stage_fd) = open_child_dir_nofollow(self.root_fd, &stage_name, euid) {
            for name in [
                self.artifact_filename.as_str(),
                self.checksum_filename.as_str(),
                BINDING_FILENAME,
            ] {
                let _ = unlink_at(stage_fd.as_fd(), name, 0);
            }
        }
        let _ = unlink_at(self.root_fd, &stage_name, libc::AT_REMOVEDIR);
    }
}

fn current_euid() -> u32 {
    // SAFETY: `geteuid` has no preconditions and is always safe to call on Unix.
    unsafe { libc::geteuid() }
}

fn fstat_fd(fd: BorrowedFd<'_>) -> io::Result<libc::stat> {
    let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: `fd` is a valid open file descriptor and `st` points to writable stack storage.
    let rc = unsafe { libc::fstat(fd.as_raw_fd(), st.as_mut_ptr()) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fstat` succeeded and fully initialized `st`.
    Ok(unsafe { st.assume_init() })
}

fn fsync_fd(fd: BorrowedFd<'_>) -> io::Result<()> {
    // SAFETY: `fd` is a valid open file descriptor.
    let rc = unsafe { libc::fsync(fd.as_raw_fd()) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn fchmod_fd(fd: BorrowedFd<'_>, mode: u32) -> io::Result<()> {
    let raw_mode = mode as libc::mode_t;
    // SAFETY: `fd` is a valid open file descriptor.
    let rc = unsafe { libc::fchmod(fd.as_raw_fd(), raw_mode) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn validate_single_component(name: &str) -> io::Result<CString> {
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.as_bytes().contains(&0)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid single path component {name:?}"),
        ));
    }
    CString::new(name)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "component contains NUL"))
}

fn open_dir_nofollow(path: &Path) -> io::Result<OwnedFd> {
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
    // SAFETY: `c_path` is a valid NUL-terminated path; `O_NOFOLLOW | O_DIRECTORY` refuses symlinks.
    let raw = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw` is a newly opened valid file descriptor exclusively owned here.
    Ok(unsafe { OwnedFd::from_raw_fd(raw) })
}

const fn stat_mode(st: &libc::stat) -> u32 {
    #[cfg(target_os = "macos")]
    {
        st.st_mode as u32
    }
    #[cfg(not(target_os = "macos"))]
    {
        st.st_mode
    }
}

fn validate_owner_dir_stat(st: &libc::stat, expected_uid: u32, label: &str) -> io::Result<()> {
    let mode = stat_mode(st);
    if (st.st_mode & libc::S_IFMT) != libc::S_IFDIR {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{label} is not a directory"),
        ));
    }
    if st.st_uid != expected_uid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{label} is not owned by the current Hub user"),
        ));
    }
    if (mode & 0o077) != 0 || (mode & 0o700) != 0o700 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "{label} must have owner-only 0700 permissions (got {:04o})",
                mode & 0o7777
            ),
        ));
    }
    Ok(())
}

fn open_or_create_storage_root(storage_root: &Path) -> io::Result<OwnedFd> {
    let euid = current_euid();
    let fd = match open_dir_nofollow(storage_root) {
        Ok(fd) => fd,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            let mut builder = DirBuilder::new();
            builder.mode(0o700);
            match builder.create(storage_root) {
                Ok(()) => {}
                Err(create_err) if create_err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(create_err) => return Err(create_err),
            }
            let fd = open_dir_nofollow(storage_root)?;
            // Explicitly clear any setgid bit inherited from parent directory.
            fchmod_fd(fd.as_fd(), 0o700)?;
            fd
        }
        Err(err) => return Err(err),
    };
    let st = fstat_fd(fd.as_fd())?;
    validate_owner_dir_stat(&st, euid, "storage_root")?;
    Ok(fd)
}

fn open_existing_storage_root(storage_root: &Path, euid: u32) -> Result<OwnedFd, SignError> {
    let fd = match open_dir_nofollow(storage_root) {
        Ok(fd) => fd,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Err(SignError::TransferFailed {
                code: error_code::OUTPUT_UNAVAILABLE,
                message: "retained signing storage root does not exist".into(),
            });
        }
        Err(err)
            if matches!(err.raw_os_error(), Some(libc::ELOOP | libc::ENOTDIR))
                || err.kind() == io::ErrorKind::PermissionDenied =>
        {
            return Err(SignError::TransferFailed {
                code: error_code::OUTPUT_MISMATCH,
                message: format!("retained signing storage root failed security checks: {err}"),
            });
        }
        Err(err) => {
            return Err(SignError::TransferFailed {
                code: error_code::OUTPUT_UNAVAILABLE,
                message: format!("open retained signing storage root: {err}"),
            });
        }
    };
    let st = fstat_fd(fd.as_fd()).map_err(|err| SignError::TransferFailed {
        code: error_code::OUTPUT_UNAVAILABLE,
        message: format!("stat retained signing storage root: {err}"),
    })?;
    validate_owner_dir_stat(&st, euid, "storage_root").map_err(|err| {
        SignError::TransferFailed {
            code: error_code::OUTPUT_MISMATCH,
            message: format!("retained signing storage root failed security checks: {err}"),
        }
    })?;
    Ok(fd)
}

fn open_child_dir_nofollow(
    parent_fd: BorrowedFd<'_>,
    name: &str,
    expected_uid: u32,
) -> io::Result<OwnedFd> {
    let c_name = validate_single_component(name)?;
    // SAFETY: `parent_fd` is a valid directory fd and `c_name` is a single NUL-terminated component.
    let raw = unsafe {
        libc::openat(
            parent_fd.as_raw_fd(),
            c_name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw` is a newly opened valid descriptor exclusively owned here.
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let st = fstat_fd(fd.as_fd())?;
    validate_owner_dir_stat(&st, expected_uid, name)?;
    Ok(fd)
}

fn mkdir_and_open_owner_dir(
    parent_fd: BorrowedFd<'_>,
    name: &str,
    expected_uid: u32,
) -> io::Result<OwnedFd> {
    let c_name = validate_single_component(name)?;
    let raw_mode = 0o700u32 as libc::mode_t;
    // SAFETY: `parent_fd` is a valid directory fd and `c_name` is a single NUL-terminated component.
    let rc = unsafe { libc::mkdirat(parent_fd.as_raw_fd(), c_name.as_ptr(), raw_mode) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    let fd = open_child_dir_nofollow(parent_fd, name, expected_uid)?;
    // Ensure exact 0700 mode without inherited setgid bits.
    fchmod_fd(fd.as_fd(), 0o700)?;
    Ok(fd)
}

fn write_owner_only_file_at(parent_fd: BorrowedFd<'_>, name: &str, bytes: &[u8]) -> io::Result<()> {
    let c_name = validate_single_component(name)?;
    let raw_mode: libc::c_uint = 0o600;
    // SAFETY: `parent_fd` is a valid directory fd, `c_name` is a single NUL-terminated component,
    // and `raw_mode` matches C variadic promotion for `mode_t`.
    let raw = unsafe {
        libc::openat(
            parent_fd.as_raw_fd(),
            c_name.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            raw_mode,
        )
    };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw` is a newly opened valid file descriptor exclusively owned by `File`.
    let mut file = unsafe { File::from_raw_fd(raw) };
    fchmod_fd(file.as_fd(), 0o600)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}

fn open_owner_only_file_at(
    parent_fd: BorrowedFd<'_>,
    name: &str,
    expected_uid: u32,
) -> io::Result<(File, libc::stat)> {
    let c_name = validate_single_component(name)?;
    // SAFETY: `parent_fd` is a valid directory fd and `c_name` is a single NUL-terminated component.
    // `O_NOFOLLOW | O_NONBLOCK` prevents symlink traversal and blocking on FIFOs before `fstat`.
    let raw = unsafe {
        libc::openat(
            parent_fd.as_raw_fd(),
            c_name.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK,
        )
    };
    if raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `raw` is a newly opened valid descriptor exclusively owned by `File`.
    let file = unsafe { File::from_raw_fd(raw) };
    let st = fstat_fd(file.as_fd())?;
    let mode = stat_mode(&st);
    if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "not a regular file",
        ));
    }
    if st.st_nlink != 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "hardlinked file is not permitted",
        ));
    }
    if st.st_uid != expected_uid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "file owner mismatch",
        ));
    }
    if (mode & 0o7777) != 0o600 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "file must have exact owner-only 0600 permissions (got {:04o})",
                mode & 0o7777
            ),
        ));
    }
    Ok((file, st))
}

fn read_owner_only_file_at(
    parent_fd: BorrowedFd<'_>,
    name: &str,
    expected_uid: u32,
    max_bytes: u64,
) -> io::Result<Vec<u8>> {
    let (mut file, st) = open_owner_only_file_at(parent_fd, name, expected_uid)?;
    let size = u64::try_from(st.st_size).unwrap_or(u64::MAX);
    if size == 0 || size > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("file size {size} is outside 1..={max_bytes}"),
        ));
    }
    let mut buf = Vec::with_capacity(usize::try_from(size).unwrap_or(0));
    (&mut file)
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut buf)?;
    if buf.len() as u64 > max_bytes {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("file exceeds {max_bytes} bytes"),
        ));
    }
    Ok(buf)
}

fn unlink_at(parent_fd: BorrowedFd<'_>, name: &str, flags: libc::c_int) -> io::Result<()> {
    let c_name = validate_single_component(name)?;
    // SAFETY: `parent_fd` is a valid directory fd and `c_name` is a single NUL-terminated component.
    let rc = unsafe { libc::unlinkat(parent_fd.as_raw_fd(), c_name.as_ptr(), flags) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn rename_dir_noreplace(parent_fd: BorrowedFd<'_>, src: &str, dst: &str) -> io::Result<()> {
    let c_src = validate_single_component(src)?;
    let c_dst = validate_single_component(dst)?;
    #[cfg(target_os = "linux")]
    {
        // SAFETY: `parent_fd` is a valid directory fd, `c_src` and `c_dst` are valid single
        // NUL-terminated components, and `RENAME_NOREPLACE` atomically refuses overwriting any
        // existing entry (including an empty directory or symlink).
        let rc = unsafe {
            libc::syscall(
                libc::SYS_renameat2,
                parent_fd.as_raw_fd(),
                c_src.as_ptr(),
                parent_fd.as_raw_fd(),
                c_dst.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        if rc == 0 {
            return Ok(());
        }
        Err(io::Error::last_os_error())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let mut st = std::mem::MaybeUninit::<libc::stat>::uninit();
        // SAFETY: `parent_fd` is a valid directory fd and `c_dst` is NUL-terminated.
        let stat_rc = unsafe {
            libc::fstatat(
                parent_fd.as_raw_fd(),
                c_dst.as_ptr(),
                st.as_mut_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        if stat_rc == 0 {
            return Err(io::Error::from_raw_os_error(libc::EEXIST));
        }
        let stat_err = io::Error::last_os_error();
        if stat_err.kind() != io::ErrorKind::NotFound {
            return Err(stat_err);
        }
        // SAFETY: `parent_fd` is a valid directory fd and `c_src`/`c_dst` are NUL-terminated.
        let rc = unsafe {
            libc::renameat(
                parent_fd.as_raw_fd(),
                c_src.as_ptr(),
                parent_fd.as_raw_fd(),
                c_dst.as_ptr(),
            )
        };
        if rc == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }
}

/// Retention policy passed to [`prune_retained`] to bound Hub local retained signing directories
/// without ever removing protected pins, in-flight operations, or SQLite history (ADR 0229).
#[derive(Debug, Clone)]
pub struct LocalPrunePolicy {
    /// Maximum number of most-recent retained revisions kept per artifact key (`>= 1`).
    pub max_releases_per_artifact: usize,
    /// Grace window protecting freshly retained directories from immediate removal.
    pub grace_window: Duration,
    /// Reference UTC timestamp (injectable for deterministic tests).
    pub now: DateTime<Utc>,
    /// Globally protected revisions (e.g., active/desired/rollback 40-hex commits).
    pub protected_global_revisions: BTreeSet<String>,
    /// Artifact-scoped protected revisions (`artifact_key -> {revision}`).
    pub protected_scoped_revisions: BTreeMap<String, BTreeSet<String>>,
    /// Protected archive SHA-256 digests referenced by nodes/tools/operations.
    pub protected_sha256s: BTreeSet<String>,
    /// Open `operations.id` UUIDs that must never be pruned.
    pub protected_operation_ids: BTreeSet<Uuid>,
    /// Pre-computed `Keep Set K = P ∪ Top-N` from `release_publications` per `artifact_key`.
    pub keep_revisions_by_artifact: BTreeMap<String, BTreeSet<String>>,
    /// Optional allowlist of `artifact_key`s permitted to be pruned during this pass. When `Some`,
    /// retained entries belonging to any other `artifact_key` are kept untouched.
    pub allowed_artifact_keys: Option<BTreeSet<String>>,
}

/// Summary of one [`prune_retained`] run on Hub local retained signing storage.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocalPruneReport {
    /// Operation UUID directory names removed from `storage_root`.
    pub pruned_operation_ids: Vec<String>,
    /// Count of retained operation directories kept.
    pub kept_dirs: usize,
    /// Count of unpinned directories outside `K` skipped due to the grace window.
    pub skipped_grace_dirs: usize,
    /// Non-fatal per-entry errors encountered while inspecting or removing directories.
    pub errors: Vec<String>,
}

struct LocalCandidate {
    op_id: Uuid,
    dir_name: String,
    revision: String,
    archive_sha256: String,
    mtime: DateTime<Utc>,
}

impl RetainedBinding {
    /// The `artifact_key` this output is published under. The target is the signing policy's stored identifier, which
    /// is not the name of its key.
    fn artifact_key(&self) -> String {
        let key = match self.target.as_str() {
            "commander" => ArtifactKey::macos_conn(),
            "agent-station" => ArtifactKey::macos_conn_server(),
            "darwin-technician" => ArtifactKey::macos_agent(),
            "orbit-app" => ArtifactKey::macos_orbit(),
            "chromium-cef-arm64" => ArtifactKey::macos_chromium(),
            other => return format!("macos/{other}"),
        };
        key.as_str()
    }

    fn retention_revision(&self) -> String {
        if self.target.as_str() == "chromium-cef-arm64" {
            match (&self.cef_version, &self.platform) {
                (Some(ver), Some(plat)) => format!("{ver}/{plat}"),
                _ => self.source_commit.clone(),
            }
        } else {
            self.source_commit.clone()
        }
    }
}

/// Prunes retained `<storage_root>/<op_id>/` directories outside the keep set `K` using the same
/// `openat(..., O_NOFOLLOW)` + owner-UID + `0700` hygiene as [`persist_retained`] and
/// [`load_and_verify_retained`].
///
/// Never modifies SQLite `operations` or `operation_idempotency_keys` (ADR 0229), never follows
/// symlinks, and never touches `.staging-*` directories or foreign-owned entries.
pub fn prune_retained(
    storage_root: &Path,
    policy: &LocalPrunePolicy,
) -> Result<LocalPruneReport, SignError> {
    validate_storage_root_path(storage_root)?;
    let euid = current_euid();

    let root_fd = match open_dir_nofollow(storage_root) {
        Ok(fd) => fd,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok(LocalPruneReport::default());
        }
        Err(err) => {
            return Err(SignError::TransferFailed {
                code: error_code::OUTPUT_MISMATCH,
                message: format!("retained signing storage root failed security checks: {err}"),
            });
        }
    };
    let root_st = fstat_fd(root_fd.as_fd()).map_err(|err| SignError::TransferFailed {
        code: error_code::OUTPUT_UNAVAILABLE,
        message: format!("stat retained signing storage root: {err}"),
    })?;
    validate_owner_dir_stat(&root_st, euid, "storage_root").map_err(|err| {
        SignError::TransferFailed {
            code: error_code::OUTPUT_MISMATCH,
            message: format!("retained signing storage root failed security checks: {err}"),
        }
    })?;

    let mut report = LocalPruneReport::default();
    let entries = read_dir_entries(root_fd.as_fd()).map_err(|err| SignError::TransferFailed {
        code: error_code::OUTPUT_UNAVAILABLE,
        message: format!("read retained signing storage root: {err}"),
    })?;

    let mut by_artifact: BTreeMap<String, Vec<LocalCandidate>> = BTreeMap::new();
    for name in entries {
        if name == "." || name == ".." || name.starts_with(".staging-") {
            continue;
        }
        let Ok(op_id) = Uuid::parse_str(&name) else {
            continue;
        };

        let op_fd = match open_child_dir_nofollow(root_fd.as_fd(), &name, euid) {
            Ok(fd) => fd,
            Err(err) => {
                report.errors.push(format!(
                    "skipping retained entry {name}: security/open check failed: {err}"
                ));
                report.kept_dirs += 1;
                continue;
            }
        };

        let binding_raw =
            match read_owner_only_file_at(op_fd.as_fd(), BINDING_FILENAME, euid, MAX_BINDING_BYTES)
            {
                Ok(bytes) => bytes,
                Err(err) => {
                    report.errors.push(format!(
                        "skipping retained entry {name}: cannot read {BINDING_FILENAME}: {err}"
                    ));
                    report.kept_dirs += 1;
                    continue;
                }
            };
        let binding: RetainedBinding = match serde_json::from_slice(&binding_raw) {
            Ok(b) => b,
            Err(err) => {
                report.errors.push(format!(
                    "skipping retained entry {name}: invalid {BINDING_FILENAME}: {err}"
                ));
                report.kept_dirs += 1;
                continue;
            }
        };
        if binding.operation_id != op_id {
            report.errors.push(format!(
                "skipping retained entry {name}: binding operation_id {} mismatch",
                binding.operation_id
            ));
            report.kept_dirs += 1;
            continue;
        }

        let mtime = open_owner_only_file_at(op_fd.as_fd(), BINDING_FILENAME, euid)
            .map(|(_, st)| stat_mtime(&st))
            .or_else(|_| fstat_fd(op_fd.as_fd()).map(|st| stat_mtime(&st)))
            .unwrap_or(policy.now);

        let artifact_key = binding.artifact_key();
        if let Some(allowed) = &policy.allowed_artifact_keys
            && !allowed.contains(&artifact_key)
        {
            report.kept_dirs += 1;
            continue;
        }
        let revision = binding.retention_revision();
        let archive_sha256 = binding.receipt_sha256().as_str().to_owned();
        by_artifact
            .entry(artifact_key)
            .or_default()
            .push(LocalCandidate {
                op_id,
                dir_name: name,
                revision,
                archive_sha256,
                mtime,
            });
    }

    let max_keep = policy.max_releases_per_artifact.max(1);
    let grace_delta =
        TimeDelta::from_std(policy.grace_window).unwrap_or_else(|_| TimeDelta::minutes(10));
    let cutoff = policy.now - grace_delta;

    let mut removed_any = false;
    for (artifact_key, mut candidates) in by_artifact {
        // Order newest-first by `(mtime DESC, op_id DESC)` so local top-N works identically even
        // when S3 release storage is not configured yet.
        candidates.sort_by(|a, b| b.mtime.cmp(&a.mtime).then_with(|| b.op_id.cmp(&a.op_id)));

        let mut keep_revisions: BTreeSet<String> = BTreeSet::new();
        for kept in [
            &policy.keep_revisions_by_artifact,
            &policy.protected_scoped_revisions,
        ] {
            keep_revisions.extend(kept.get(&artifact_key).into_iter().flatten().cloned());
        }

        // Select top-N distinct revisions present on local disk when the ledger keep set does not
        // already provide N revisions (e.g., S3 unconfigured or local builds ahead of S3).
        let mut local_top_revisions: BTreeSet<String> = BTreeSet::new();
        for cand in &candidates {
            if local_top_revisions.len() >= max_keep {
                break;
            }
            local_top_revisions.insert(cand.revision.clone());
        }
        keep_revisions.extend(local_top_revisions);

        // Keep at most one (newest) local operation directory per kept revision unless another
        // operation ID is explicitly protected as open.
        let mut kept_revisions_seen: BTreeSet<String> = BTreeSet::new();

        for cand in candidates {
            let explicitly_protected = policy.protected_operation_ids.contains(&cand.op_id)
                || policy.protected_global_revisions.contains(&cand.revision)
                || policy.protected_sha256s.contains(&cand.archive_sha256);

            if explicitly_protected {
                kept_revisions_seen.insert(cand.revision);
                report.kept_dirs += 1;
                continue;
            }

            if keep_revisions.contains(&cand.revision)
                && kept_revisions_seen.insert(cand.revision.clone())
            {
                report.kept_dirs += 1;
                continue;
            }

            // Outside keep set (or duplicate older op for same revision): enforce grace window.
            if cand.mtime > cutoff {
                report.skipped_grace_dirs += 1;
                report.kept_dirs += 1;
                continue;
            }

            match remove_retained_child_dir(root_fd.as_fd(), &cand.dir_name, euid) {
                Ok(()) => {
                    removed_any = true;
                    report.pruned_operation_ids.push(cand.dir_name);
                }
                Err(err) => {
                    report.errors.push(format!(
                        "prune retained directory {} ({artifact_key}/{}): {err}",
                        cand.dir_name, cand.revision
                    ));
                    report.kept_dirs += 1;
                }
            }
        }
    }

    if removed_any && let Err(err) = fsync_fd(root_fd.as_fd()) {
        report
            .errors
            .push(format!("fsync retained storage root after prune: {err}"));
    }

    report.pruned_operation_ids.sort();
    Ok(report)
}

fn remove_retained_child_dir(
    root_fd: BorrowedFd<'_>,
    op_dir_name: &str,
    euid: u32,
) -> io::Result<()> {
    let op_fd = open_child_dir_nofollow(root_fd, op_dir_name, euid)?;
    let files = read_dir_entries(op_fd.as_fd())?;
    for entry in files {
        if entry == "." || entry == ".." {
            continue;
        }
        // Only unlink non-directory entries inside `op_fd` (never recurses, never follows symlinks).
        unlink_at(op_fd.as_fd(), &entry, 0)?;
    }
    drop(op_fd);
    unlink_at(root_fd, op_dir_name, libc::AT_REMOVEDIR)
}

fn read_dir_entries(dir_fd: BorrowedFd<'_>) -> io::Result<Vec<String>> {
    // Duplicate `dir_fd` because `fdopendir` takes ownership of the descriptor and `closedir` closes it.
    // SAFETY: `dir_fd` is a valid open directory file descriptor.
    let dup_raw = unsafe { libc::fcntl(dir_fd.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
    if dup_raw < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `dup_raw` is an exclusively owned valid directory descriptor.
    let dir_ptr = unsafe { libc::fdopendir(dup_raw) };
    if dir_ptr.is_null() {
        let err = io::Error::last_os_error();
        // SAFETY: `fdopendir` failed so `dup_raw` is still open and owned here.
        unsafe {
            libc::close(dup_raw);
        }
        return Err(err);
    }

    struct DirGuard(*mut libc::DIR);
    impl Drop for DirGuard {
        fn drop(&mut self) {
            // SAFETY: `self.0` is a valid `DIR*` returned by `fdopendir`.
            unsafe {
                libc::closedir(self.0);
            }
        }
    }
    let guard = DirGuard(dir_ptr);

    // SAFETY: `guard.0` is a valid `DIR*` positioned at an arbitrary offset; rewind to start.
    unsafe {
        libc::rewinddir(guard.0);
    }

    let mut names = Vec::new();
    loop {
        clear_errno();
        // SAFETY: `guard.0` is a valid `DIR*` exclusively owned by `guard`.
        let entry = unsafe { libc::readdir(guard.0) };
        if entry.is_null() {
            let err = current_errno();
            if err != 0 {
                return Err(io::Error::from_raw_os_error(err));
            }
            break;
        }
        // SAFETY: `entry` is non-null and `d_name` is a NUL-terminated C string within `dirent`.
        let c_name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
        if let Ok(name) = c_name.to_str() {
            names.push(name.to_owned());
        }
    }
    Ok(names)
}

#[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
fn errno_ptr() -> *mut libc::c_int {
    // SAFETY: `__error` returns the thread-local errno pointer and has no preconditions.
    unsafe { libc::__error() }
}

#[cfg(target_os = "linux")]
fn errno_ptr() -> *mut libc::c_int {
    // SAFETY: `__errno_location` returns the thread-local errno pointer and has no preconditions.
    unsafe { libc::__errno_location() }
}

fn clear_errno() {
    // SAFETY: `errno_ptr()` returns a valid writable thread-local `c_int` pointer.
    unsafe {
        *errno_ptr() = 0;
    }
}

fn current_errno() -> libc::c_int {
    // SAFETY: `errno_ptr()` returns a valid readable thread-local `c_int` pointer.
    unsafe { *errno_ptr() }
}

fn stat_mtime(st: &libc::stat) -> DateTime<Utc> {
    let secs = st.st_mtime;
    let nanos = u32::try_from(st.st_mtime_nsec).unwrap_or(0);
    DateTime::from_timestamp(secs, nanos).unwrap_or_else(Utc::now)
}
