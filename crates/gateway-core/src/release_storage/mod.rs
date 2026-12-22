//! UpCloud S3 Release Artifact Storage (`orbit-releases`), streaming multipart publisher, and
//! max-`N` retention pruning (S3 + Hub local retained signing disk).
//!
//! ## Immutable Key Layout
//! - `macos/commander/<commit_40hex>/<filename>` (+ `.sha256`, `manifest.json`)
//! - `macos/station/<commit_40hex>/<filename>` (+ `.sha256`, `manifest.json`)
//! - `macos/technician/<commit_40hex>/<filename>` (+ `.sha256`, `manifest.json`)
//! - `macos/chromium/<cef_version>/<platform>/<filename>` (+ `.sha256`, `manifest.json`)
//! - `linux/station/<commit_40hex>/<filename>` (+ `.sha256`, `manifest.json`)
//! - `static/<artifact_id>/<version_or_sha>/<filename>` (+ `.sha256`, `manifest.json`)
//!
//! `hub-backups/` belongs to [`crate::hub_backup`] and is never an artifact key: the pruner
//! neither lists nor deletes below it.

pub mod config;
pub mod promotion;
pub mod prune;
pub mod publish;
pub mod s3;

#[cfg(test)]
pub(crate) mod tests;

use std::fmt;

use orbit_proto::macos_signing::is_valid_source_commit;

pub use config::{
    ConfigError, DEFAULT_MAX_RELEASES_PER_ARTIFACT, LedgerError, MAX_RELEASES_PER_ARTIFACT_LIMIT,
    NewPublication, PublicationRecord, ReleaseStorageConfig, ReleaseStorageStatus,
    ReleaseStorageUpdate,
};
pub use promotion::{
    ActivePromotion, NewPromotion, PromotionError, PromotionOutcome, Publication, PublicationStep,
    StoredManifest,
};
pub use prune::{
    ArtifactPruneSummary, DEFAULT_PRUNE_GRACE_WINDOW, PruneOptions, PruneReport, run_prune,
    run_prune_with_config,
};
pub use publish::{
    IMMUTABLE_CONFLICT_CODE, MANIFEST_SCHEMA_VERSION, PublishError, PublishOutcome, PublishRequest,
    ReleaseManifest, checksum_sidecar_line, publish_artifact, publish_artifact_with_options,
};
pub use s3::{
    DEFAULT_PRESIGN_TTL_SECS, ListedObject, MAX_PRESIGN_TTL_SECS, MULTIPART_CHUNK_BYTES,
    ObjectHead, S3Client, S3Credentials, S3Destination, S3Error, http_client,
};

/// Closed immutable artifact key families under the release bucket.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ArtifactKey {
    /// `macos/commander` — revision is `<commit_40hex>`.
    MacosCommander,
    /// `macos/station` — revision is `<commit_40hex>`.
    MacosStation,
    /// `macos/orbit` — revision is `<commit_40hex>`.
    MacosOrbit,
    /// Standalone Remote Control releases by source commit.
    MacosRemoteControl,
    /// `macos/annotator` — revision is `<commit_40hex>`.
    MacosAnnotator,
    /// `macos/operator` — revision is `<commit_40hex>`.
    MacosOperator,
    /// `macos/vault` — revision is `<commit_40hex>`.
    MacosVault,
    /// `macos/technician` — revision is `<commit_40hex>`.
    MacosTechnician,
    /// `macos/chromium` — revision is `<cef_version>/<platform>`.
    MacosChromium,
    /// `linux/station` — revision is `<commit_40hex>`.
    LinuxStation,
    /// `static/<artifact_id>` — revision is `<version_or_sha>`.
    Static(String),
}

/// Canonical immutable S3 object keys for one `(artifact_key, revision, filename)` release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseObjectPaths {
    /// Trailing-slash prefix `<artifact_key>/<revision>/`.
    pub prefix: String,
    /// Archive object key `<artifact_key>/<revision>/<filename>`.
    pub archive_key: String,
    /// Checksum sidecar object key `<artifact_key>/<revision>/<filename>.sha256`.
    pub checksum_key: String,
    /// Commit-marker manifest key `<artifact_key>/<revision>/manifest.json`.
    pub manifest_key: String,
}

impl ArtifactKey {
    /// Parses a canonical `artifact_key` string (`macos/commander`, `macos/station`,
    /// `macos/technician`, `macos/chromium`, `linux/station`, or `static/<artifact_id>`).
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "macos/commander" => Ok(Self::MacosCommander),
            "macos/station" => Ok(Self::MacosStation),
            "macos/orbit" => Ok(Self::MacosOrbit),
            "macos/remote-control" => Ok(Self::MacosRemoteControl),
            "macos/annotator" => Ok(Self::MacosAnnotator),
            "macos/operator" => Ok(Self::MacosOperator),
            "macos/vault" => Ok(Self::MacosVault),
            "macos/technician" => Ok(Self::MacosTechnician),
            "macos/chromium" => Ok(Self::MacosChromium),
            "linux/station" => Ok(Self::LinuxStation),
            other => {
                if let Some(artifact_id) = other.strip_prefix("static/") {
                    validate_segment(artifact_id, "artifact_id")?;
                    Ok(Self::Static(artifact_id.to_owned()))
                } else {
                    Err(format!("unsupported release artifact_key {raw:?}"))
                }
            }
        }
    }

    /// Canonical string form used as the S3 prefix root and `release_publications.artifact_key`.
    #[must_use]
    pub fn as_str(&self) -> String {
        match self {
            Self::MacosCommander => "macos/commander".to_owned(),
            Self::MacosStation => "macos/station".to_owned(),
            Self::MacosOrbit => "macos/orbit".to_owned(),
            Self::MacosRemoteControl => "macos/remote-control".to_owned(),
            Self::MacosAnnotator => "macos/annotator".to_owned(),
            Self::MacosOperator => "macos/operator".to_owned(),
            Self::MacosVault => "macos/vault".to_owned(),
            Self::MacosTechnician => "macos/technician".to_owned(),
            Self::MacosChromium => "macos/chromium".to_owned(),
            Self::LinuxStation => "linux/station".to_owned(),
            Self::Static(id) => format!("static/{id}"),
        }
    }

    /// Number of path segments comprising a revision under this artifact key (2 for Chromium
    /// `<cef_version>/<platform>`, 1 for all other families).
    #[must_use]
    pub const fn revision_depth(&self) -> usize {
        match self {
            Self::MacosChromium => 2,
            Self::MacosCommander
            | Self::MacosStation
            | Self::MacosOrbit
            | Self::MacosRemoteControl
            | Self::MacosAnnotator
            | Self::MacosOperator
            | Self::MacosVault
            | Self::MacosTechnician
            | Self::LinuxStation
            | Self::Static(_) => 1,
        }
    }

    /// Validates `revision` according to the immutable key layout for this artifact family.
    pub fn validate_revision(&self, revision: &str) -> Result<(), String> {
        match self {
            Self::MacosCommander
            | Self::MacosStation
            | Self::MacosOrbit
            | Self::MacosRemoteControl
            | Self::MacosAnnotator
            | Self::MacosOperator
            | Self::MacosVault
            | Self::MacosTechnician
            | Self::LinuxStation => {
                if !is_valid_source_commit(revision) {
                    return Err(format!(
                        "revision for {} must be a 40-character lowercase hex commit SHA",
                        self.as_str()
                    ));
                }
                Ok(())
            }
            Self::MacosChromium => {
                let mut parts = revision.split('/');
                let Some(cef_version) = parts.next() else {
                    return Err("chromium revision must be <cef_version>/<platform>".into());
                };
                let Some(platform) = parts.next() else {
                    return Err("chromium revision must be <cef_version>/<platform>".into());
                };
                if parts.next().is_some() {
                    return Err(
                        "chromium revision must contain exactly <cef_version>/<platform>".into(),
                    );
                }
                validate_segment(cef_version, "cef_version")?;
                validate_segment(platform, "platform")?;
                Ok(())
            }
            Self::Static(artifact_id) => {
                validate_segment(artifact_id, "artifact_id")?;
                validate_segment(revision, "version_or_sha")?;
                Ok(())
            }
        }
    }

    /// Computes canonical immutable S3 paths for `(self, revision, filename)`.
    pub fn object_paths(
        &self,
        revision: &str,
        filename: &str,
    ) -> Result<ReleaseObjectPaths, String> {
        self.validate_revision(revision)?;
        validate_segment(filename, "filename")?;
        if filename == "manifest.json" || filename.ends_with(".sha256") {
            return Err(format!(
                "archive filename {filename:?} collides with reserved sidecar/manifest name"
            ));
        }
        let prefix = format!("{}/{revision}/", self.as_str());
        Ok(ReleaseObjectPaths {
            archive_key: format!("{prefix}{filename}"),
            checksum_key: format!("{prefix}{filename}.sha256"),
            manifest_key: format!("{prefix}manifest.json"),
            prefix,
        })
    }

    /// Extracts `<revision>` from an S3 object key listed under `<artifact_key>/`.
    #[must_use]
    pub fn revision_from_object_key(&self, object_key: &str) -> Option<String> {
        let base = format!("{}/", self.as_str());
        let rest = object_key.strip_prefix(&base)?;
        let parts: Vec<&str> = rest.split('/').collect();
        let depth = self.revision_depth();
        if parts.len() <= depth {
            return None;
        }
        let revision = parts[..depth].join("/");
        self.validate_revision(&revision).ok()?;
        Some(revision)
    }
}

impl fmt::Display for ArtifactKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.as_str())
    }
}

fn validate_segment(segment: &str, label: &str) -> Result<(), String> {
    if segment.is_empty()
        || segment == "."
        || segment == ".."
        || segment.contains('/')
        || segment.contains('\\')
        || segment.len() > 128
        || !segment.bytes().all(|b| b.is_ascii_graphic())
    {
        return Err(format!("invalid {label} path segment {segment:?}"));
    }
    Ok(())
}
