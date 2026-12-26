//! UpCloud S3 Release Artifact Storage (`orbit-releases`), streaming multipart publisher, and
//! max-`N` retention pruning (S3 + Hub local retained signing disk).
//!
//! ## Immutable Key Layout
//! - `macos/conn/<commit_40hex>/<filename>` (+ `.sha256`, `manifest.json`)
//! - `macos/conn-server/<commit_40hex>/<filename>` (+ `.sha256`, `manifest.json`)
//! - `macos/agent/<commit_40hex>/<filename>` (+ `.sha256`, `manifest.json`)
//! - `macos/{commander,station,technician}/<commit_40hex>/<filename>`: releases of the same three
//!   products published before those keys. Read, presigned, protected and pruned; Orbit's own signing
//!   never writes them.
//! - `macos/orbit/<commit_40hex>/<filename>` (+ `.sha256`, `manifest.json`)
//! - `macos/remote-control/<commit_40hex>/<filename>` (+ `.sha256`, `manifest.json`)
//! - `macos/chromium/<cef_version>/<platform>/<filename>` (+ `.sha256`, `manifest.json`)
//! - `linux/conn-server/<commit_40hex>/<filename>` (+ `.sha256`, `manifest.json`)
//! - `linux/station/<commit_40hex>/<filename>`: Linux Conn Server releases mirrored before
//!   `linux/conn-server`. Read, presigned, protected and pruned, never written.
//! - `static/<artifact_id>/<version_or_sha>/<filename>` (+ `.sha256`, `manifest.json`)
//!
//! `hub-backups/` belongs to [`crate::hub_backup`] and is never an artifact key: the pruner
//! neither lists nor deletes below it.

pub mod config;
pub mod prune;
pub mod publish;
pub mod s3;

#[cfg(test)]
pub(crate) mod tests;

use std::fmt;

use orbit_proto::macos_app_install::ApprovedMacApp;
use orbit_proto::macos_signing::is_valid_source_commit;

pub use config::{
    ConfigError, DEFAULT_MAX_RELEASES_PER_ARTIFACT, LedgerError, MAX_RELEASES_PER_ARTIFACT_LIMIT,
    NewPublication, PublicationRecord, ReleaseStorageConfig, ReleaseStorageStatus,
    ReleaseStorageUpdate,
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

/// Namespace under the release bucket (`macos/<slug>`, `linux/<slug>`, `static/<slug>`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ArtifactNamespace {
    /// macOS release artifacts (`macos/<slug>/<commit_40hex>/<filename>`, or
    /// `macos/chromium/<cef_version>/<platform>/<filename>`).
    Macos,
    /// Linux release artifacts (`linux/<slug>/<commit_40hex>/<filename>`).
    Linux,
    /// Static versioned assets (`static/<slug>/<version_or_sha>/<filename>`).
    Static,
}

impl ArtifactNamespace {
    /// Canonical lowercase path prefix for this namespace.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Macos => "macos",
            Self::Linux => "linux",
            Self::Static => "static",
        }
    }

    /// Parses a namespace prefix (`"macos"`, `"linux"`, or `"static"`).
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "macos" => Some(Self::Macos),
            "linux" => Some(Self::Linux),
            "static" => Some(Self::Static),
            _ => None,
        }
    }
}

/// Validated generic immutable artifact key (`<namespace>/<slug>`) under the release bucket.
///
/// Validates `slug` against `^[a-z0-9][a-z0-9-]{0,63}$` and unconditionally refuses `"hub-backups"`
/// (reserved for [`crate::hub_backup`]).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ArtifactKey {
    namespace: ArtifactNamespace,
    slug: String,
}

/// Validates an [`ArtifactKey`] slug: `^[a-z0-9][a-z0-9-]{0,63}$`, unconditionally refusing
/// `"hub-backups"`.
#[must_use]
pub fn is_valid_artifact_slug(slug: &str) -> bool {
    let bytes = slug.as_bytes();
    (1..=64).contains(&bytes.len())
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
        && slug != "hub-backups"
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
    /// Constructs a validated [`ArtifactKey`] in `namespace` with `slug`.
    pub fn new(namespace: ArtifactNamespace, slug: impl Into<String>) -> Result<Self, String> {
        let slug = slug.into();
        if !is_valid_artifact_slug(&slug) {
            return Err(format!(
                "invalid release artifact slug {slug:?} (expected ^[a-z0-9][a-z0-9-]{{0,63}}$ and not 'hub-backups')"
            ));
        }
        Ok(Self { namespace, slug })
    }

    /// Constructs a validated `macos/<slug>` artifact key.
    pub fn macos(slug: impl Into<String>) -> Result<Self, String> {
        Self::new(ArtifactNamespace::Macos, slug)
    }

    /// Constructs a validated `linux/<slug>` artifact key.
    pub fn linux(slug: impl Into<String>) -> Result<Self, String> {
        Self::new(ArtifactNamespace::Linux, slug)
    }

    /// Constructs a validated `static/<slug>` artifact key.
    pub fn static_asset(slug: impl Into<String>) -> Result<Self, String> {
        Self::new(ArtifactNamespace::Static, slug)
    }

    /// Built-in helper constructor for `macos/conn`, where new Conn for Mac releases go.
    #[must_use]
    pub fn macos_conn() -> Self {
        Self {
            namespace: ArtifactNamespace::Macos,
            slug: "conn".to_owned(),
        }
    }

    /// Built-in helper constructor for `macos/conn-server`, where new macOS Conn Server releases go.
    #[must_use]
    pub fn macos_conn_server() -> Self {
        Self {
            namespace: ArtifactNamespace::Macos,
            slug: "conn-server".to_owned(),
        }
    }

    /// Built-in helper constructor for `macos/agent`, where new macOS Orbit Agent releases go.
    #[must_use]
    pub fn macos_agent() -> Self {
        Self {
            namespace: ArtifactNamespace::Macos,
            slug: "agent".to_owned(),
        }
    }

    /// Every key that can hold a Conn for Mac macOS release: [`Self::macos_conn`], then the older
    /// [`Self::former_macos_conn`].
    #[must_use]
    pub fn macos_conn_keys() -> [Self; 2] {
        [Self::macos_conn(), Self::former_macos_conn()]
    }

    /// Every key that can hold a Conn Server macOS release: [`Self::macos_conn_server`], then the older
    /// [`Self::former_macos_conn_server`].
    #[must_use]
    pub fn macos_conn_server_keys() -> [Self; 2] {
        [Self::macos_conn_server(), Self::former_macos_conn_server()]
    }

    /// Every key that can hold an Orbit Agent macOS release: [`Self::macos_agent`], then the older
    /// [`Self::former_macos_agent`].
    #[must_use]
    pub fn macos_agent_keys() -> [Self; 2] {
        [Self::macos_agent(), Self::former_macos_agent()]
    }

    /// The keys a delivery target configured with this key reads publications from, in order. A renamed
    /// built-in app has two: its older key serves until the current one has a publication, also when a
    /// configured pipeline still names the older one. Delivery and the pruner's pins both use this.
    #[must_use]
    pub fn delivery_keys(&self, builtin: Option<ApprovedMacApp>) -> Vec<Self> {
        if builtin.is_some() {
            for keys in [Self::macos_conn_keys(), Self::macos_conn_server_keys()] {
                if keys.contains(self) {
                    return keys.into();
                }
            }
        }
        vec![self.clone()]
    }

    /// Built-in helper constructor for `macos/commander`, Conn for Mac's older key.
    #[must_use]
    pub fn former_macos_conn() -> Self {
        Self {
            namespace: ArtifactNamespace::Macos,
            slug: "commander".to_owned(),
        }
    }

    /// Built-in helper constructor for `macos/station`, the macOS Conn Server's older key.
    #[must_use]
    pub fn former_macos_conn_server() -> Self {
        Self {
            namespace: ArtifactNamespace::Macos,
            slug: "station".to_owned(),
        }
    }

    /// Built-in helper constructor for `macos/orbit`.
    #[must_use]
    pub fn macos_orbit() -> Self {
        Self {
            namespace: ArtifactNamespace::Macos,
            slug: "orbit".to_owned(),
        }
    }

    /// Built-in helper constructor for `macos/remote-control`.
    #[must_use]
    pub fn macos_remote_control() -> Self {
        Self {
            namespace: ArtifactNamespace::Macos,
            slug: "remote-control".to_owned(),
        }
    }

    /// Built-in helper constructor for `macos/technician`, the macOS Orbit Agent's older key.
    #[must_use]
    pub fn former_macos_agent() -> Self {
        Self {
            namespace: ArtifactNamespace::Macos,
            slug: "technician".to_owned(),
        }
    }

    /// Built-in helper constructor for `macos/chromium`.
    #[must_use]
    pub fn macos_chromium() -> Self {
        Self {
            namespace: ArtifactNamespace::Macos,
            slug: "chromium".to_owned(),
        }
    }

    /// Built-in helper constructor for `linux/conn-server`, where new Linux Conn Server releases go.
    #[must_use]
    pub fn linux_conn_server() -> Self {
        Self {
            namespace: ArtifactNamespace::Linux,
            slug: "conn-server".to_owned(),
        }
    }

    /// Every key that can hold a Linux Conn Server release a node runs: [`Self::linux_conn_server`],
    /// then the older [`Self::former_linux_conn_server`].
    #[must_use]
    pub fn linux_conn_server_keys() -> [Self; 2] {
        [Self::linux_conn_server(), Self::former_linux_conn_server()]
    }

    /// Built-in helper constructor for `linux/station`, the Linux Conn Server's older key.
    #[must_use]
    pub fn former_linux_conn_server() -> Self {
        Self {
            namespace: ArtifactNamespace::Linux,
            slug: "station".to_owned(),
        }
    }

    /// Parses a canonical `artifact_key` string (`<namespace>/<slug>`, e.g. `macos/acme-app`,
    /// `linux/conn-server`, `static/docs-bundle`), unconditionally refusing `hub-backups`.
    pub fn parse(raw: &str) -> Result<Self, String> {
        if raw == "hub-backups" || raw.starts_with("hub-backups/") {
            return Err(format!("refusing reserved hub-backups key {raw:?}"));
        }
        let Some((ns_str, slug)) = raw.split_once('/') else {
            return Err(format!("unsupported release artifact_key {raw:?}"));
        };
        if slug.contains('/') {
            return Err(format!("unsupported release artifact_key {raw:?}"));
        }
        let Some(namespace) = ArtifactNamespace::parse(ns_str) else {
            return Err(format!("unsupported release artifact_key {raw:?}"));
        };
        Self::new(namespace, slug)
    }

    /// Returns this key's namespace.
    #[must_use]
    pub const fn namespace(&self) -> ArtifactNamespace {
        self.namespace
    }

    /// Returns this key's validated slug.
    #[must_use]
    pub fn slug(&self) -> &str {
        &self.slug
    }

    /// Returns whether this key is `macos/chromium` (which uses 2-segment `<cef_version>/<platform>` revisions).
    #[must_use]
    pub fn is_macos_chromium(&self) -> bool {
        self.namespace == ArtifactNamespace::Macos && self.slug == "chromium"
    }

    /// Returns whether this key holds Linux Conn Server releases ([`Self::linux_conn_server_keys`]).
    #[must_use]
    pub fn holds_linux_conn_server(&self) -> bool {
        self.namespace == ArtifactNamespace::Linux
            && matches!(self.slug.as_str(), "conn-server" | "station")
    }

    /// Canonical string form used as the S3 prefix root and `release_publications.artifact_key`.
    #[must_use]
    pub fn as_str(&self) -> String {
        format!("{}/{}", self.namespace.as_str(), self.slug)
    }

    /// Number of path segments comprising a revision under this artifact key (2 for
    /// `macos/chromium` `<cef_version>/<platform>`, 1 for all other keys).
    #[must_use]
    pub fn revision_depth(&self) -> usize {
        if self.is_macos_chromium() { 2 } else { 1 }
    }

    /// Validates `revision` according to the immutable key layout for this artifact family.
    pub fn validate_revision(&self, revision: &str) -> Result<(), String> {
        if self.is_macos_chromium() {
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
            return Ok(());
        }
        match self.namespace {
            ArtifactNamespace::Macos | ArtifactNamespace::Linux => {
                if !is_valid_source_commit(revision) {
                    return Err(format!(
                        "revision for {} must be a 40-character lowercase hex commit SHA",
                        self.as_str()
                    ));
                }
                Ok(())
            }
            ArtifactNamespace::Static => {
                validate_segment(&self.slug, "artifact_id")?;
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
