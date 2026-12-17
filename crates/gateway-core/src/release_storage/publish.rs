//! Immutable release artifact publisher with streaming SHA-256 verification and strict
//! commit-marker upload ordering (archive -> `.sha256` -> `manifest.json`).

use std::fmt;
use std::path::Path;

use chrono::{DateTime, Utc};
use data_encoding::HEXLOWER;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use tokio::io::AsyncReadExt as _;

use crate::api::constant_time_eq;

use super::config::{self, LedgerError, NewPublication, PublicationRecord};
use super::s3::{MULTIPART_CHUNK_BYTES, S3Client, S3Error};
use super::{ArtifactKey, ReleaseObjectPaths};

/// Machine-readable error code when an immutable `(artifact_key, revision)` slot already holds
/// conflicting artifact bytes or metadata.
pub const IMMUTABLE_CONFLICT_CODE: &str = "release_storage.immutable_conflict";

/// Upper bound when reading an existing `manifest.json` from S3 (64 KiB).
const MAX_MANIFEST_BYTES: usize = 64 * 1024;

/// Upper bound when reading an existing `.sha256` sidecar from S3 (512 bytes).
const MAX_CHECKSUM_BYTES: usize = 512;

/// Buffer size for streaming local SHA-256 verification before upload (64 KiB).
const HASH_READ_BUF_BYTES: usize = 64 * 1024;

/// Schema version for `manifest.json` commit markers stored in S3.
pub const MANIFEST_SCHEMA_VERSION: u32 = 1;

/// Commit-marker JSON written as `<artifact_key>/<revision>/manifest.json` LAST in every publish.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseManifest {
    pub schema_version: u32,
    pub artifact_key: String,
    pub revision: String,
    pub archive_filename: String,
    pub archive_sha256: String,
    pub archive_bytes: u64,
    pub checksum_filename: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signing_operation_id: Option<String>,
    pub published_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub metadata: Value,
}

/// Request to publish one verified local release artifact file into S3.
#[derive(Debug, Clone)]
pub struct PublishRequest<'a> {
    pub artifact_key: ArtifactKey,
    pub revision: &'a str,
    pub archive_filename: &'a str,
    pub archive_path: &'a Path,
    pub expected_sha256: &'a str,
    pub expected_bytes: u64,
    pub signing_operation_id: Option<&'a str>,
    pub metadata: Value,
}

/// Outcome of publishing one artifact to S3.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PublishOutcome {
    /// Uploaded archive, `.sha256`, and `manifest.json`, and recorded `release_publications`.
    Published {
        paths: ReleaseObjectPaths,
        manifest: ReleaseManifest,
        record: PublicationRecord,
    },
    /// Existing S3 `manifest.json` and archive already matched the exact SHA-256 and byte count.
    AlreadyPublished {
        paths: ReleaseObjectPaths,
        manifest: ReleaseManifest,
        record: PublicationRecord,
    },
}

impl PublishOutcome {
    #[must_use]
    pub fn paths(&self) -> &ReleaseObjectPaths {
        match self {
            Self::Published { paths, .. } | Self::AlreadyPublished { paths, .. } => paths,
        }
    }

    #[must_use]
    pub fn record(&self) -> &PublicationRecord {
        match self {
            Self::Published { record, .. } | Self::AlreadyPublished { record, .. } => record,
        }
    }
}

/// Errors returned by [`publish_artifact`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PublishError {
    /// Existing immutable object/manifest/ledger disagrees with the candidate digest or size.
    ImmutableConflict(String),
    /// Invalid key, revision, filename, or digest input.
    Validation(String),
    /// Local artifact file could not be read or disagreed with expected digest/size.
    LocalIntegrity(String),
    /// S3 client error during HEAD, GET, PUT, or multipart upload.
    S3(S3Error),
    /// SQLite ledger update error.
    Ledger(LedgerError),
}

impl PublishError {
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::ImmutableConflict(_) => IMMUTABLE_CONFLICT_CODE,
            Self::Validation(_) => "release_storage.validation_failed",
            Self::LocalIntegrity(_) => "release_storage.local_integrity_failed",
            Self::S3(_) => "release_storage.s3_failed",
            Self::Ledger(LedgerError::ImmutableConflict(_)) => IMMUTABLE_CONFLICT_CODE,
            Self::Ledger(LedgerError::Database(_)) => "release_storage.database_failed",
        }
    }
}

impl fmt::Display for PublishError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ImmutableConflict(msg) => write!(f, "{IMMUTABLE_CONFLICT_CODE}: {msg}"),
            Self::Validation(msg) => write!(f, "validation failed: {msg}"),
            Self::LocalIntegrity(msg) => write!(f, "local archive integrity check failed: {msg}"),
            Self::S3(err) => write!(f, "S3 publish failed: {err}"),
            Self::Ledger(err) => write!(f, "release publication ledger failed: {err}"),
        }
    }
}

impl std::error::Error for PublishError {}

impl From<S3Error> for PublishError {
    fn from(err: S3Error) -> Self {
        Self::S3(err)
    }
}

impl From<LedgerError> for PublishError {
    fn from(err: LedgerError) -> Self {
        match err {
            LedgerError::ImmutableConflict(msg) => Self::ImmutableConflict(msg),
            other => Self::Ledger(other),
        }
    }
}

/// Publishes one verified local release artifact to S3 using the default 8 MiB multipart chunk size.
pub async fn publish_artifact(
    s3: &S3Client<'_>,
    request: &PublishRequest<'_>,
) -> Result<PublishOutcome, PublishError> {
    publish_artifact_with_options(s3, request, MULTIPART_CHUNK_BYTES, Utc::now()).await
}

/// Publishes one verified local release artifact with explicit multipart part size and timestamp
/// (used by deterministic tests).
pub async fn publish_artifact_with_options(
    s3: &S3Client<'_>,
    request: &PublishRequest<'_>,
    part_size: usize,
    now: DateTime<Utc>,
) -> Result<PublishOutcome, PublishError> {
    if !is_valid_sha256_hex(request.expected_sha256) {
        return Err(PublishError::Validation(
            "expected_sha256 must be a 64-character lowercase hex string".into(),
        ));
    }
    if request.expected_bytes == 0 {
        return Err(PublishError::Validation(
            "expected_bytes must be positive".into(),
        ));
    }

    let paths = request
        .artifact_key
        .object_paths(request.revision, request.archive_filename)
        .map_err(PublishError::Validation)?;
    let artifact_key_str = request.artifact_key.as_str();

    // 1. Stream-verify local file byte length and SHA-256 without buffering the full archive.
    verify_local_file_digest(
        request.archive_path,
        request.expected_bytes,
        request.expected_sha256,
    )
    .await?;

    // 2. Check existing S3 `manifest.json` + archive first (immutable idempotency vs conflict).
    let manifest_head = s3.head_object(&paths.manifest_key).await?;
    let archive_head = s3.head_object(&paths.archive_key).await?;

    if manifest_head.is_some() {
        let raw_manifest = s3
            .get_object_bytes(&paths.manifest_key, MAX_MANIFEST_BYTES)
            .await?
            .ok_or_else(|| {
                PublishError::ImmutableConflict(format!(
                    "{} vanished during verification",
                    paths.manifest_key
                ))
            })?;
        let existing_manifest: ReleaseManifest =
            serde_json::from_slice(&raw_manifest).map_err(|err| {
                PublishError::ImmutableConflict(format!(
                    "existing {} is malformed: {err}",
                    paths.manifest_key
                ))
            })?;
        let digest_matches = constant_time_eq(
            existing_manifest.archive_sha256.as_bytes(),
            request.expected_sha256.as_bytes(),
        );
        let archive_matches = archive_head
            .as_ref()
            .is_some_and(|head| head.content_length == request.expected_bytes);
        let expected_checksum_line =
            checksum_sidecar_line(request.expected_sha256, request.archive_filename);
        let checksum_matches = s3
            .get_object_bytes(&paths.checksum_key, MAX_CHECKSUM_BYTES)
            .await?
            .is_some_and(|bytes| constant_time_eq(&bytes, expected_checksum_line.as_bytes()));

        if digest_matches
            && existing_manifest.archive_bytes == request.expected_bytes
            && existing_manifest.archive_filename == request.archive_filename
            && existing_manifest.artifact_key == artifact_key_str
            && existing_manifest.revision == request.revision
            && archive_matches
            && checksum_matches
        {
            let record = config::record_publication(&NewPublication {
                artifact_key: &artifact_key_str,
                revision: request.revision,
                s3_prefix: &paths.prefix,
                archive_filename: request.archive_filename,
                archive_sha256: request.expected_sha256,
                archive_bytes: request.expected_bytes,
                signing_operation_id: request.signing_operation_id,
                published_at: existing_manifest.published_at,
            })
            .await?;
            return Ok(PublishOutcome::AlreadyPublished {
                paths,
                manifest: existing_manifest,
                record,
            });
        }

        return Err(PublishError::ImmutableConflict(format!(
            "refusing to overwrite existing immutable release at {} (existing sha256={} bytes={}, candidate sha256={} bytes={})",
            paths.prefix,
            existing_manifest.archive_sha256,
            existing_manifest.archive_bytes,
            request.expected_sha256,
            request.expected_bytes
        )));
    }

    // No commit-marker manifest yet: still fail closed if an existing archive or checksum sidecar
    // disagrees with our candidate digest or byte length.
    if let Some(head) = archive_head.as_ref()
        && head.content_length != request.expected_bytes
    {
        return Err(PublishError::ImmutableConflict(format!(
            "existing archive {} has {} bytes, refusing to overwrite with {} bytes",
            paths.archive_key, head.content_length, request.expected_bytes
        )));
    }
    if let Some(existing_checksum) = s3
        .get_object_bytes(&paths.checksum_key, MAX_CHECKSUM_BYTES)
        .await?
    {
        let expected_line =
            checksum_sidecar_line(request.expected_sha256, request.archive_filename);
        if !constant_time_eq(&existing_checksum, expected_line.as_bytes()) {
            return Err(PublishError::ImmutableConflict(format!(
                "existing checksum sidecar {} disagrees with candidate digest",
                paths.checksum_key
            )));
        }
    }

    // 3. Check SQLite ledger BEFORE uploading so a known conflict fails fast without writing to S3.
    if let Some(existing) = config::find_publication(&artifact_key_str, request.revision).await? {
        let same_digest = constant_time_eq(
            existing.archive_sha256.as_bytes(),
            request.expected_sha256.as_bytes(),
        );
        if !same_digest
            || existing.archive_bytes != request.expected_bytes
            || existing.archive_filename != request.archive_filename
        {
            return Err(PublishError::ImmutableConflict(format!(
                "ledger conflict for {}/{}: existing sha256={} bytes={}",
                artifact_key_str, request.revision, existing.archive_sha256, existing.archive_bytes
            )));
        }
    }

    // 4. Upload in strict order: archive -> `.sha256` -> `manifest.json` LAST (commit marker).
    let content_type = archive_content_type(request.archive_filename);
    s3.put_multipart_from_file_with_part_size(
        &paths.archive_key,
        request.archive_path,
        content_type,
        part_size,
    )
    .await?;

    let checksum_line = checksum_sidecar_line(request.expected_sha256, request.archive_filename);
    s3.put_object_bytes(
        &paths.checksum_key,
        checksum_line.into_bytes(),
        "text/plain; charset=utf-8",
    )
    .await?;

    let manifest = ReleaseManifest {
        schema_version: MANIFEST_SCHEMA_VERSION,
        artifact_key: artifact_key_str.clone(),
        revision: request.revision.to_owned(),
        archive_filename: request.archive_filename.to_owned(),
        archive_sha256: request.expected_sha256.to_owned(),
        archive_bytes: request.expected_bytes,
        checksum_filename: format!("{}.sha256", request.archive_filename),
        signing_operation_id: request.signing_operation_id.map(str::to_owned),
        published_at: now,
        metadata: request.metadata.clone(),
    };
    let manifest_bytes = serde_json::to_vec_pretty(&manifest)
        .map_err(|err| PublishError::Validation(format!("serialize manifest: {err}")))?;
    s3.put_object_bytes(&paths.manifest_key, manifest_bytes, "application/json")
        .await?;

    let record = config::record_publication(&NewPublication {
        artifact_key: &artifact_key_str,
        revision: request.revision,
        s3_prefix: &paths.prefix,
        archive_filename: request.archive_filename,
        archive_sha256: request.expected_sha256,
        archive_bytes: request.expected_bytes,
        signing_operation_id: request.signing_operation_id,
        published_at: now,
    })
    .await?;

    Ok(PublishOutcome::Published {
        paths,
        manifest,
        record,
    })
}

/// Formats the standard `<64-hex>  <basename>\n` SHA-256 sidecar contents.
#[must_use]
pub fn checksum_sidecar_line(sha256: &str, basename: &str) -> String {
    format!("{sha256}  {basename}\n")
}

fn archive_content_type(filename: &str) -> &'static str {
    if filename.ends_with(".zip") {
        "application/zip"
    } else if filename.ends_with(".tar.gz")
        || filename.ends_with(".tgz")
        || filename.ends_with(".gz")
    {
        "application/gzip"
    } else {
        "application/octet-stream"
    }
}

fn is_valid_sha256_hex(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

async fn verify_local_file_digest(
    path: &Path,
    expected_bytes: u64,
    expected_sha256: &str,
) -> Result<(), PublishError> {
    let mut file = tokio::fs::File::open(path)
        .await
        .map_err(|err| PublishError::LocalIntegrity(format!("open archive file: {err}")))?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; HASH_READ_BUF_BYTES];
    let mut total: u64 = 0;

    loop {
        let n = file
            .read(&mut buf)
            .await
            .map_err(|err| PublishError::LocalIntegrity(format!("read archive file: {err}")))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total = total.saturating_add(n as u64);
    }

    if total != expected_bytes {
        return Err(PublishError::LocalIntegrity(format!(
            "local archive length {total} did not match expected {expected_bytes} bytes"
        )));
    }
    let actual_sha = HEXLOWER.encode(&hasher.finalize());
    if !constant_time_eq(actual_sha.as_bytes(), expected_sha256.as_bytes()) {
        return Err(PublishError::LocalIntegrity(format!(
            "local archive SHA-256 {actual_sha} did not match expected {expected_sha256}"
        )));
    }
    Ok(())
}
