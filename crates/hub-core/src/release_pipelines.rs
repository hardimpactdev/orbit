//! Generic, config-driven Hub release pipeline definitions, validation, SQLite CRUD, and
//! startup TOML import.
//!
//! Layer A (Hub orchestration ONLY): declares source repository, branch, workflow path, CI gate
//! and provenance jobs, S3 storage key/retention, and capability/tag-based node selectors.
//! Never carries Apple Team IDs, signing identities, device UDIDs, entitlements, provisioning
//! profiles, local filesystem paths, or secrets — all of those remain exclusively in root-owned
//! local policy files on the signing, iOS delivery, and target macOS nodes.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::Path;

use chrono::{DateTime, Utc};
use orbit_proto::macos_app_install::{ApprovedMacApp, MacAppInstallScope};
use orbit_proto::macos_signing::{
    ApprovedBinary, ApprovedBundle, MAX_ARCHIVE_BYTES, TargetId, is_valid_bundle_identifier,
    is_valid_source_commit, is_valid_target_id,
};
use orbit_proto::state::KnownRoles;
use serde::{Deserialize, Serialize};

use crate::db;
use crate::release_storage::{ArtifactKey, MAX_RELEASES_PER_ARTIFACT_LIMIT};

/// Supported schema version for `release-pipelines.toml`.
pub const RELEASE_PIPELINES_SCHEMA_VERSION: u32 = 1;

/// Optional environment variable pointing at a TOML file to idempotently import on Hub boot.
pub const ENV_RELEASE_PIPELINES_CONFIG: &str = "ORBIT_RELEASE_PIPELINES_CONFIG";

/// Maximum accepted TOML file size for startup or API import (512 KiB).
pub const MAX_PIPELINES_TOML_BYTES: usize = 512 * 1024;

/// Maximum number of pipelines accepted in one import document.
pub const MAX_PIPELINES_PER_IMPORT: usize = 128;

/// Maximum number of tags stored on a single node or selector.
pub const MAX_NODE_TAGS: usize = 32;

const DEFAULT_BRANCH: &str = "main";
const DEFAULT_IOS_COOLDOWN_SECS: u64 = 900;
const DEFAULT_IOS_DEBOUNCE_SECS: u64 = 120;
const DEFAULT_IOS_DEBOUNCE_MAX_WAIT_SECS: u64 = 360;

fn default_true() -> bool {
    true
}

fn default_branch() -> String {
    DEFAULT_BRANCH.to_owned()
}

fn default_install_scope() -> MacAppInstallScope {
    MacAppInstallScope::Applications
}

fn default_ios_cooldown_secs() -> u64 {
    DEFAULT_IOS_COOLDOWN_SECS
}

fn default_ios_debounce_secs() -> u64 {
    DEFAULT_IOS_DEBOUNCE_SECS
}

fn default_ios_debounce_max_wait_secs() -> u64 {
    DEFAULT_IOS_DEBOUNCE_MAX_WAIT_SECS
}

/// Validates a lowercase node tag (`^[a-z0-9][a-z0-9-]{0,31}$`).
#[must_use]
pub fn is_valid_node_tag(tag: &str) -> bool {
    let bytes = tag.as_bytes();
    (1..=32).contains(&bytes.len())
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-')
}

/// Validates and deduplicates a list of node tags, preserving order.
///
/// # Errors
/// Returns a validation error if any tag is malformed or the list exceeds [`MAX_NODE_TAGS`].
pub fn validate_node_tags(tags: &[String]) -> Result<Vec<String>, PipelineConfigError> {
    if tags.len() > MAX_NODE_TAGS {
        return Err(PipelineConfigError::Validation {
            field: "tags".into(),
            message: format!("at most {MAX_NODE_TAGS} node tags are allowed"),
        });
    }
    let mut seen = BTreeSet::new();
    let mut normalized = Vec::with_capacity(tags.len());
    for tag in tags {
        if !is_valid_node_tag(tag) {
            return Err(PipelineConfigError::Validation {
                field: "tags".into(),
                message: format!(
                    "invalid node tag {tag:?} (expected 1..=32 lowercase [a-z0-9-] starting with a letter or digit)"
                ),
            });
        }
        if seen.insert(tag.as_str()) {
            normalized.push(tag.clone());
        }
    }
    Ok(normalized)
}

/// Validates a GitHub `owner/repo` repository slug (`^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$`).
#[must_use]
pub fn is_valid_repository_slug(repo: &str) -> bool {
    let Some((owner, name)) = repo.split_once('/') else {
        return false;
    };
    if name.contains('/') {
        return false;
    }
    let valid_part = |part: &str| {
        (1..=100).contains(&part.len())
            && !matches!(part, "." | "..")
            && !part.contains("..")
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
    };
    valid_part(owner) && valid_part(name)
}

/// Validates a safe release archive filename template (supports `{commit}` placeholder, no `/`,
/// no `\`, no `..`, must end with `.zip`).
pub fn validate_archive_filename_template(template: &str) -> Result<(), String> {
    if template.is_empty() || template.len() > 180 {
        return Err("archive_filename must be 1..=180 characters".into());
    }
    if template.starts_with('.')
        || template.contains('/')
        || template.contains('\\')
        || template.contains("..")
    {
        return Err(
            "archive_filename must be a safe basename without leading '.', '/', '\\', or '..'"
                .into(),
        );
    }
    if template.bytes().any(|b| b.is_ascii_control() || b == b' ') {
        return Err("archive_filename must not contain whitespace or control characters".into());
    }
    if !template.ends_with(".zip") {
        return Err("archive_filename must end with '.zip'".into());
    }
    if template == "manifest.json" || template.ends_with(".sha256") {
        return Err("archive_filename collides with reserved manifest or sidecar filename".into());
    }
    let sample_commit = "0123456789abcdef0123456789abcdef01234567";
    let rendered = template.replace("{commit}", sample_commit);
    if rendered.contains('{') || rendered.contains('}') {
        return Err(
            "archive_filename supports only the '{commit}' placeholder (no other braces)".into(),
        );
    }
    if !rendered
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(
            "archive_filename may contain only ASCII letters, digits, '.', '_', '-', and '{commit}'"
                .into(),
        );
    }
    Ok(())
}

/// Renders an archive filename template by substituting `{commit}` with a validated 40-hex commit.
///
/// # Errors
/// Fails closed if `commit` is not a valid 40-hex lowercase SHA or the template is invalid.
pub fn render_archive_filename(template: &str, commit: &str) -> Result<String, String> {
    if !is_valid_source_commit(commit) {
        return Err("commit must be a 40-character lowercase hex SHA".into());
    }
    validate_archive_filename_template(template)?;
    Ok(template.replace("{commit}", commit))
}

/// Errors produced while parsing, validating, or persisting release pipeline configuration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PipelineConfigError {
    Validation { field: String, message: String },
    NotFound(String),
    Database(String),
}

impl PipelineConfigError {
    fn validation(field: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Validation {
            field: field.into(),
            message: message.into(),
        }
    }
}

impl fmt::Display for PipelineConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Validation { field, message } => write!(f, "{field}: {message}"),
            Self::NotFound(id) => write!(f, "release pipeline {id:?} not found"),
            Self::Database(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for PipelineConfigError {}

/// Top-level TOML document for importing Hub release pipelines (`schema = 1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleasePipelinesFile {
    pub schema: u32,
    #[serde(default)]
    pub rollout: RolloutConfig,
    #[serde(default)]
    pub pipelines: Vec<ReleasePipeline>,
}

/// Global rollout policy declared alongside pipelines.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RolloutConfig {
    #[serde(default)]
    pub canary_node_tags: Vec<String>,
}

/// Pipeline family handled by Hub release orchestration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PipelineKind {
    MacosApp,
    MacosBinary,
    MacosChromium,
    IosDevice,
}

impl PipelineKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MacosApp => "macos_app",
            Self::MacosBinary => "macos_binary",
            Self::MacosChromium => "macos_chromium",
            Self::IosDevice => "ios_device",
        }
    }
}

/// One config-driven Hub release pipeline entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleasePipeline {
    pub id: TargetId,
    pub kind: PipelineKind,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Optional logical Orbit tool package slug (defaults to `id` when omitted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package: Option<String>,
    /// Optional human-readable display name shown on Orbit-managed Tool records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    pub source: PipelineSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signing: Option<PipelineSigning>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storage: Option<PipelineStorage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<PipelineDelivery>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ios_delivery: Option<PipelineIosDelivery>,
}

/// GitHub Actions CI source and provenance verification contract for one pipeline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PipelineSource {
    pub repository: String,
    #[serde(default = "default_branch")]
    pub branch: String,
    pub workflow_path: String,
    #[serde(default)]
    pub gate_jobs: Vec<String>,
    pub build_job: String,
    pub attest_job: String,
    pub verify_job: String,
    pub verify_steps: Vec<String>,
    pub verified_artifact_prefix: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stage_artifact_prefix: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unpinned_bootstrap_step: Option<String>,
    #[serde(default = "default_true")]
    pub build_job_implies_signing_intent: bool,
    #[serde(default = "default_true")]
    pub build_after_checks_verdict: bool,
    #[serde(default)]
    pub allowed_build_runner_labels: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_inner_payload_bytes: Option<u64>,
}

/// Signing node routing for a macOS app or binary pipeline (zero secrets or entitlements).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PipelineSigning {
    pub target_id: TargetId,
    #[serde(default)]
    pub node_selector: NodeSelector,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_plist_key: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub helpers: Vec<TargetId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub identifier: Option<String>,
}

/// Immutable S3 release artifact storage coordinates and per-artifact retention policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PipelineStorage {
    pub artifact_key: String,
    pub archive_filename: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_releases: Option<usize>,
}

impl PipelineStorage {
    /// Parses and returns the validated [`ArtifactKey`].
    pub fn parsed_artifact_key(&self) -> Result<ArtifactKey, String> {
        ArtifactKey::parse(&self.artifact_key)
    }
}

/// macOS `.app` rollout targeting for `macos.app_install` (zero local paths or launchd labels).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PipelineDelivery {
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub target_id: TargetId,
    #[serde(default = "default_install_scope")]
    pub scope: MacAppInstallScope,
    #[serde(default)]
    pub node_selector: NodeSelector,
    #[serde(default)]
    pub restart_if_running: bool,
}

/// iOS device delivery routing for `ios_device` pipelines (opaque alias; UDIDs stay on Mac).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PipelineIosDelivery {
    pub target_id: TargetId,
    pub device_alias: String,
    #[serde(default)]
    pub node_selector: NodeSelector,
    #[serde(default = "default_ios_cooldown_secs")]
    pub cooldown_secs: u64,
    #[serde(default = "default_ios_debounce_secs")]
    pub debounce_secs: u64,
    #[serde(default = "default_ios_debounce_max_wait_secs")]
    pub debounce_max_wait_secs: u64,
}

/// Capability, platform, name, and tag selector used to choose signing, iOS, or install nodes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeSelector {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capability: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub names: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
}

impl NodeSelector {
    /// Returns `true` when no constraints are configured on this selector.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.capability.is_none()
            && self.platform.is_none()
            && self.names.is_empty()
            && self.tags.is_empty()
    }

    /// Returns whether `node` (with reported `known` roles/capabilities) satisfies every constraint
    /// in this selector.
    ///
    /// - `platform`: exact match against `node.platform`.
    /// - `capability`: `known.supports(cap)`.
    /// - `names`: when non-empty, `node.name` must appear in `self.names`.
    /// - `tags`: when non-empty, `node.tags` must contain EVERY tag listed in `self.tags`.
    #[must_use]
    pub fn matches(&self, node: &db::Node, known: &KnownRoles) -> bool {
        if let Some(platform) = self.platform.as_deref()
            && node.platform != platform
        {
            return false;
        }
        if let Some(capability) = self.capability.as_deref()
            && !known.supports(capability)
        {
            return false;
        }
        if !self.names.is_empty() && !self.names.iter().any(|name| name == &node.name) {
            return false;
        }
        if !self.tags.is_empty()
            && !self
                .tags
                .iter()
                .all(|required| node.tags.iter().any(|t| t == required))
        {
            return false;
        }
        true
    }

    fn validate(&self, prefix: &str) -> Result<(), PipelineConfigError> {
        if let Some(cap) = self.capability.as_deref()
            && (cap.is_empty()
                || cap.len() > 64
                || !cap.bytes().all(|b| {
                    b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
                }))
        {
            return Err(PipelineConfigError::validation(
                format!("{prefix}.capability"),
                format!("invalid capability identifier {cap:?}"),
            ));
        }
        if let Some(platform) = self.platform.as_deref()
            && !matches!(platform, "macos" | "linux")
        {
            return Err(PipelineConfigError::validation(
                format!("{prefix}.platform"),
                format!("unsupported selector platform {platform:?} (expected 'macos' or 'linux')"),
            ));
        }
        if self.names.len() > 64 {
            return Err(PipelineConfigError::validation(
                format!("{prefix}.names"),
                "at most 64 node names are allowed in a selector",
            ));
        }
        for name in &self.names {
            if name.is_empty()
                || name.len() > 63
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            {
                return Err(PipelineConfigError::validation(
                    format!("{prefix}.names"),
                    format!("invalid node name {name:?}"),
                ));
            }
        }
        validate_node_tags(&self.tags).map_err(|err| match err {
            PipelineConfigError::Validation { message, .. } => {
                PipelineConfigError::validation(format!("{prefix}.tags"), message)
            }
            other => other,
        })?;
        Ok(())
    }
}

/// Stored SQLite row view returned by CRUD helpers and the HTTP API.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleasePipelineRecord {
    pub pipeline: ReleasePipeline,
    pub updated_at: DateTime<Utc>,
}

/// Outcome of importing a `ReleasePipelinesFile` TOML document into SQLite.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ImportPipelinesSummary {
    pub imported: usize,
    pub pipeline_ids: Vec<String>,
    pub canary_node_tags: Vec<String>,
}

impl ReleasePipelinesFile {
    /// Parses and strictly validates a `release-pipelines.toml` document.
    pub fn parse_toml(raw: &str) -> Result<Self, PipelineConfigError> {
        let parsed = Self::decode_toml(raw)?;
        parsed.validate()?;
        Ok(parsed)
    }

    fn decode_toml(raw: &str) -> Result<Self, PipelineConfigError> {
        if raw.len() > MAX_PIPELINES_TOML_BYTES {
            return Err(PipelineConfigError::validation(
                "body",
                format!("TOML document exceeds maximum size of {MAX_PIPELINES_TOML_BYTES} bytes"),
            ));
        }
        toml::from_str(raw).map_err(|err| {
            PipelineConfigError::validation(
                "body",
                format!("invalid release pipelines TOML: {err}"),
            )
        })
    }

    /// Validates schema version, rollout tags, duplicate IDs, and every pipeline entry.
    pub fn validate(&self) -> Result<(), PipelineConfigError> {
        if self.schema != RELEASE_PIPELINES_SCHEMA_VERSION {
            return Err(PipelineConfigError::validation(
                "schema",
                format!(
                    "unsupported schema version {} (expected {RELEASE_PIPELINES_SCHEMA_VERSION})",
                    self.schema
                ),
            ));
        }
        validate_node_tags(&self.rollout.canary_node_tags).map_err(|err| match err {
            PipelineConfigError::Validation { message, .. } => {
                PipelineConfigError::validation("rollout.canary_node_tags", message)
            }
            other => other,
        })?;
        if self.pipelines.len() > MAX_PIPELINES_PER_IMPORT {
            return Err(PipelineConfigError::validation(
                "pipelines",
                format!("at most {MAX_PIPELINES_PER_IMPORT} pipelines may be imported at once"),
            ));
        }
        let mut seen_ids = BTreeSet::new();
        for pipeline in &self.pipelines {
            pipeline.validate()?;
            if !seen_ids.insert(pipeline.id.as_str()) {
                return Err(PipelineConfigError::validation(
                    "pipelines",
                    format!("duplicate release pipeline id {:?}", pipeline.id.as_str()),
                ));
            }
        }
        Ok(())
    }
}

/// Maximum UTF-8 byte length of a pipeline's optional `display_name`.
pub const MAX_PIPELINE_DISPLAY_NAME_BYTES: usize = 128;

/// A field that names a built-in app or signing target by a name it had before.
#[derive(Debug, Clone, PartialEq, Eq)]
struct FormerName {
    field: &'static str,
    former: String,
    present: &'static str,
}

impl FormerName {
    fn new(field: &'static str, former: &str, present: Option<&'static str>) -> Option<Self> {
        present.map(|present| Self {
            field,
            former: former.to_owned(),
            present,
        })
    }
}

/// The present slug of the built-in Mac app that was called `name`.
fn present_app(name: &str) -> Option<&'static str> {
    match name {
        "commander" => Some(ApprovedMacApp::ConnMac.slug()),
        "station" => Some(ApprovedMacApp::ConnServer.slug()),
        _ => None,
    }
}

/// The present wire name of the built-in signing target of a `kind` pipeline that was called `name`.
fn present_signing_target(kind: PipelineKind, name: &str) -> Option<&'static str> {
    match (kind, name) {
        (PipelineKind::MacosApp, "conn_gpui") => Some(ApprovedBundle::Conn.wire_name()),
        (PipelineKind::MacosApp, "station") => Some(ApprovedBundle::ConnServer.wire_name()),
        (PipelineKind::MacosBinary, "darwin_technician") => {
            Some(ApprovedBinary::DarwinAgent.wire_name())
        }
        _ => None,
    }
}

impl ReleasePipeline {
    /// What a pipeline that says no more is known by: its `id`. An operator keeps the id of a `macos_app` pipeline that is
    /// a built-in app's former name, but the app's Tools are not recorded under that name any more.
    fn own_name(&self) -> &str {
        match present_app(self.id.as_str()) {
            Some(present) if self.kind == PipelineKind::MacosApp => present,
            _ => self.id.as_str(),
        }
    }

    /// The Tool package this pipeline's releases are recorded under: `package`, else [`Self::own_name`].
    #[must_use]
    pub fn effective_package(&self) -> &str {
        self.package.as_deref().unwrap_or_else(|| self.own_name())
    }

    /// The app this pipeline installs: the delivery's target, else [`Self::own_name`].
    #[must_use]
    pub fn delivery_target(&self) -> &str {
        self.delivery
            .as_ref()
            .map_or_else(|| self.own_name(), |delivery| delivery.target_id.as_str())
    }

    /// Every field that still names a built-in by a former name. The `id` is the operator's own name, so it is none.
    fn former_names(&self) -> Vec<FormerName> {
        let mut found = Vec::new();
        if let Some(signing) = &self.signing {
            let name = signing.target_id.as_str();
            let present = present_signing_target(self.kind, name);
            found.extend(FormerName::new("signing.target_id", name, present));
        }
        if self.kind == PipelineKind::MacosApp {
            let target = self.delivery.as_ref().map(|d| d.target_id.as_str());
            for (field, name) in [
                ("delivery.target_id", target),
                ("package", self.package.as_deref()),
            ] {
                found.extend(name.and_then(|name| FormerName::new(field, name, present_app(name))));
            }
        }
        found
    }

    /// Gives every field [`Self::former_names`] finds its present name, and returns what changed for the log.
    pub(crate) fn upgrade_former_names(&mut self) -> Vec<String> {
        let former = self.former_names();
        for name in &former {
            let target = || TargetId::parse(name.present).expect("a wire name is a target ID");
            match name.field {
                "signing.target_id" => {
                    if let Some(signing) = self.signing.as_mut() {
                        signing.target_id = target();
                    }
                }
                "delivery.target_id" => {
                    if let Some(delivery) = self.delivery.as_mut() {
                        delivery.target_id = target();
                    }
                }
                _ => self.package = Some(name.present.to_owned()),
            }
        }
        former
            .into_iter()
            .map(|name| format!("{} {:?} is now {:?}", name.field, name.former, name.present))
            .collect()
    }

    /// Strictly validates every field and cross-field invariant of this pipeline definition.
    pub fn validate(&self) -> Result<(), PipelineConfigError> {
        self.id
            .validate()
            .map_err(|msg| PipelineConfigError::validation("id", msg))?;
        if let Some(name) = self.former_names().first() {
            return Err(PipelineConfigError::validation(
                name.field,
                format!(
                    "{:?} no longer names a built-in target; use {:?}",
                    name.former, name.present
                ),
            ));
        }
        if let Some(pkg) = self.package.as_deref()
            && !is_valid_target_id(pkg)
        {
            return Err(PipelineConfigError::validation(
                "package",
                format!(
                    "invalid package {pkg:?} (expected ^[a-z0-9][a-z0-9._-]{{0,63}}$ without '..')"
                ),
            ));
        }
        if let Some(display_name) = self.display_name.as_deref()
            && (display_name.trim().is_empty()
                || display_name.len() > MAX_PIPELINE_DISPLAY_NAME_BYTES
                || display_name.chars().any(char::is_control))
        {
            return Err(PipelineConfigError::validation(
                "display_name",
                format!(
                    "display_name must be non-empty, at most {MAX_PIPELINE_DISPLAY_NAME_BYTES} bytes, and contain no control characters"
                ),
            ));
        }
        self.source.validate()?;

        if let Some(signing) = &self.signing {
            signing.validate()?;
        }
        if let Some(storage) = &self.storage {
            storage.validate()?;
        }
        if let Some(delivery) = &self.delivery {
            delivery.validate()?;
        }
        if let Some(ios) = &self.ios_delivery {
            ios.validate()?;
        }

        match self.kind {
            PipelineKind::MacosApp => {
                if self.signing.is_none() {
                    return Err(PipelineConfigError::validation(
                        "signing",
                        "macos_app pipelines require a signing configuration",
                    ));
                }
                if self.storage.is_none() {
                    return Err(PipelineConfigError::validation(
                        "storage",
                        "macos_app pipelines require a storage configuration",
                    ));
                }
                if self.ios_delivery.is_some() {
                    return Err(PipelineConfigError::validation(
                        "ios_delivery",
                        "ios_delivery is only permitted for ios_device pipelines",
                    ));
                }
            }
            PipelineKind::MacosBinary => {
                match &self.signing {
                    None => {
                        return Err(PipelineConfigError::validation(
                            "signing",
                            "macos_binary pipelines require a signing configuration",
                        ));
                    }
                    Some(signing) if signing.identifier.is_none() => {
                        return Err(PipelineConfigError::validation(
                            "signing.identifier",
                            "macos_binary pipelines require signing.identifier",
                        ));
                    }
                    Some(_) => {}
                }
                if self.storage.is_none() {
                    return Err(PipelineConfigError::validation(
                        "storage",
                        "macos_binary pipelines require a storage configuration",
                    ));
                }
                if self.delivery.is_some() {
                    return Err(PipelineConfigError::validation(
                        "delivery",
                        "macos_binary pipelines cannot configure macOS .app delivery",
                    ));
                }
                if self.ios_delivery.is_some() {
                    return Err(PipelineConfigError::validation(
                        "ios_delivery",
                        "ios_delivery is only permitted for ios_device pipelines",
                    ));
                }
            }
            PipelineKind::MacosChromium => {
                if self.storage.is_none() {
                    return Err(PipelineConfigError::validation(
                        "storage",
                        "macos_chromium pipelines require a storage configuration",
                    ));
                }
                if self.delivery.is_some() {
                    return Err(PipelineConfigError::validation(
                        "delivery",
                        "macos_chromium pipelines cannot configure macOS .app delivery",
                    ));
                }
                if self.ios_delivery.is_some() {
                    return Err(PipelineConfigError::validation(
                        "ios_delivery",
                        "ios_delivery is only permitted for ios_device pipelines",
                    ));
                }
            }
            PipelineKind::IosDevice => {
                if self.ios_delivery.is_none() {
                    return Err(PipelineConfigError::validation(
                        "ios_delivery",
                        "ios_device pipelines require an ios_delivery configuration",
                    ));
                }
                if self.signing.is_some() {
                    return Err(PipelineConfigError::validation(
                        "signing",
                        "ios_device pipelines must not configure macOS signing",
                    ));
                }
                if self.delivery.is_some() {
                    return Err(PipelineConfigError::validation(
                        "delivery",
                        "ios_device pipelines must not configure macOS .app delivery",
                    ));
                }
            }
        }
        Ok(())
    }
}

impl PipelineSource {
    fn validate(&self) -> Result<(), PipelineConfigError> {
        if !is_valid_repository_slug(&self.repository) {
            return Err(PipelineConfigError::validation(
                "source.repository",
                format!(
                    "invalid repository {:?} (expected 'owner/repo' matching ^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$)",
                    self.repository
                ),
            ));
        }
        if self.branch.is_empty()
            || self.branch.len() > 128
            || self.branch.starts_with('/')
            || self.branch.ends_with('/')
            || self.branch.contains("..")
            || self
                .branch
                .bytes()
                .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
        {
            return Err(PipelineConfigError::validation(
                "source.branch",
                format!("invalid git branch name {:?}", self.branch),
            ));
        }
        if !self.workflow_path.starts_with(".github/workflows/")
            || !(self.workflow_path.ends_with(".yml") || self.workflow_path.ends_with(".yaml"))
            || self.workflow_path.len() > 255
            || self.workflow_path.contains("..")
            || self.workflow_path.contains('\\')
            || self
                .workflow_path
                .bytes()
                .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
        {
            return Err(PipelineConfigError::validation(
                "source.workflow_path",
                format!(
                    "invalid workflow_path {:?} (expected '.github/workflows/<file>.yml' or '.yaml')",
                    self.workflow_path
                ),
            ));
        }
        let workflow_file = self
            .workflow_path
            .strip_prefix(".github/workflows/")
            .unwrap_or_default();
        if workflow_file.is_empty() || workflow_file.contains('/') {
            return Err(PipelineConfigError::validation(
                "source.workflow_path",
                "workflow_path must name a single file directly under .github/workflows/",
            ));
        }
        if self.gate_jobs.len() > 16 {
            return Err(PipelineConfigError::validation(
                "source.gate_jobs",
                "at most 16 gate_jobs are allowed",
            ));
        }
        let mut seen_gates = BTreeSet::new();
        for job in &self.gate_jobs {
            validate_job_or_step_name("source.gate_jobs", job)?;
            if !seen_gates.insert(job.as_str()) {
                return Err(PipelineConfigError::validation(
                    "source.gate_jobs",
                    format!("duplicate gate job {job:?}"),
                ));
            }
        }
        validate_job_or_step_name("source.build_job", &self.build_job)?;
        validate_job_or_step_name("source.attest_job", &self.attest_job)?;
        validate_job_or_step_name("source.verify_job", &self.verify_job)?;
        if self.verify_steps.is_empty() || self.verify_steps.len() > 32 {
            return Err(PipelineConfigError::validation(
                "source.verify_steps",
                "verify_steps must contain 1..=32 step names",
            ));
        }
        let mut seen_steps = BTreeSet::new();
        for step in &self.verify_steps {
            validate_job_or_step_name("source.verify_steps", step)?;
            if !seen_steps.insert(step.as_str()) {
                return Err(PipelineConfigError::validation(
                    "source.verify_steps",
                    format!("duplicate verify step {step:?}"),
                ));
            }
        }
        validate_artifact_prefix(
            "source.verified_artifact_prefix",
            &self.verified_artifact_prefix,
        )?;
        if let Some(stage_prefix) = self.stage_artifact_prefix.as_deref() {
            validate_artifact_prefix("source.stage_artifact_prefix", stage_prefix)?;
        }
        if let Some(bootstrap) = self.unpinned_bootstrap_step.as_deref() {
            validate_job_or_step_name("source.unpinned_bootstrap_step", bootstrap)?;
        }
        if self.allowed_build_runner_labels.len() > 16 {
            return Err(PipelineConfigError::validation(
                "source.allowed_build_runner_labels",
                "at most 16 allowed_build_runner_labels are allowed",
            ));
        }
        for label in &self.allowed_build_runner_labels {
            if label.is_empty()
                || label.len() > 64
                || label.contains("..")
                || !label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
            {
                return Err(PipelineConfigError::validation(
                    "source.allowed_build_runner_labels",
                    format!("invalid runner label {label:?}"),
                ));
            }
        }
        if let Some(max_bytes) = self.max_inner_payload_bytes
            && (max_bytes == 0 || max_bytes > MAX_ARCHIVE_BYTES)
        {
            return Err(PipelineConfigError::validation(
                "source.max_inner_payload_bytes",
                format!("max_inner_payload_bytes must be within 1..={MAX_ARCHIVE_BYTES}"),
            ));
        }
        Ok(())
    }
}

impl PipelineSigning {
    fn validate(&self) -> Result<(), PipelineConfigError> {
        self.target_id
            .validate()
            .map_err(|msg| PipelineConfigError::validation("signing.target_id", msg))?;
        self.node_selector.validate("signing.node_selector")?;
        if let Some(key) = self.commit_plist_key.as_deref()
            && (key.is_empty()
                || key.len() > 128
                || !key
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')))
        {
            return Err(PipelineConfigError::validation(
                "signing.commit_plist_key",
                format!("invalid Info.plist commit key {key:?}"),
            ));
        }
        if self.helpers.len() > 32 {
            return Err(PipelineConfigError::validation(
                "signing.helpers",
                "at most 32 helper targets are allowed",
            ));
        }
        let mut seen_helpers = BTreeSet::new();
        for helper in &self.helpers {
            helper
                .validate()
                .map_err(|msg| PipelineConfigError::validation("signing.helpers", msg))?;
            if !seen_helpers.insert(helper.as_str()) {
                return Err(PipelineConfigError::validation(
                    "signing.helpers",
                    format!("duplicate helper target {:?}", helper.as_str()),
                ));
            }
        }
        if let Some(id) = self.identifier.as_deref()
            && !is_valid_bundle_identifier(id)
        {
            return Err(PipelineConfigError::validation(
                "signing.identifier",
                format!("invalid reverse-DNS signing identifier {id:?}"),
            ));
        }
        Ok(())
    }
}

impl PipelineStorage {
    fn validate(&self) -> Result<(), PipelineConfigError> {
        ArtifactKey::parse(&self.artifact_key)
            .map_err(|msg| PipelineConfigError::validation("storage.artifact_key", msg))?;
        validate_archive_filename_template(&self.archive_filename)
            .map_err(|msg| PipelineConfigError::validation("storage.archive_filename", msg))?;
        if let Some(max_releases) = self.max_releases
            && (max_releases == 0 || max_releases > MAX_RELEASES_PER_ARTIFACT_LIMIT as usize)
        {
            return Err(PipelineConfigError::validation(
                "storage.max_releases",
                format!("max_releases must be between 1 and {MAX_RELEASES_PER_ARTIFACT_LIMIT}"),
            ));
        }
        Ok(())
    }
}

impl PipelineDelivery {
    fn validate(&self) -> Result<(), PipelineConfigError> {
        self.target_id
            .validate()
            .map_err(|msg| PipelineConfigError::validation("delivery.target_id", msg))?;
        self.node_selector.validate("delivery.node_selector")?;
        Ok(())
    }
}

impl PipelineIosDelivery {
    fn validate(&self) -> Result<(), PipelineConfigError> {
        self.target_id
            .validate()
            .map_err(|msg| PipelineConfigError::validation("ios_delivery.target_id", msg))?;
        if !is_valid_target_id(&self.device_alias) {
            return Err(PipelineConfigError::validation(
                "ios_delivery.device_alias",
                format!(
                    "invalid device_alias {:?} (expected opaque ^[a-z0-9][a-z0-9._-]{{0,63}}$ without '..')",
                    self.device_alias
                ),
            ));
        }
        self.node_selector.validate("ios_delivery.node_selector")?;
        if self.cooldown_secs > 86_400 {
            return Err(PipelineConfigError::validation(
                "ios_delivery.cooldown_secs",
                "cooldown_secs must be at most 86400",
            ));
        }
        if self.debounce_secs > 3600 {
            return Err(PipelineConfigError::validation(
                "ios_delivery.debounce_secs",
                "debounce_secs must be at most 3600",
            ));
        }
        if self.debounce_max_wait_secs < self.debounce_secs || self.debounce_max_wait_secs > 7200 {
            return Err(PipelineConfigError::validation(
                "ios_delivery.debounce_max_wait_secs",
                "debounce_max_wait_secs must be >= debounce_secs and at most 7200",
            ));
        }
        Ok(())
    }
}

fn validate_job_or_step_name(field: &str, value: &str) -> Result<(), PipelineConfigError> {
    if value.trim().is_empty() || value.len() > 255 || value.bytes().any(|b| b.is_ascii_control()) {
        return Err(PipelineConfigError::validation(
            field,
            format!("invalid job or step name {value:?}"),
        ));
    }
    Ok(())
}

fn validate_artifact_prefix(field: &str, value: &str) -> Result<(), PipelineConfigError> {
    if value.is_empty()
        || value.len() > 128
        || value.contains("..")
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(PipelineConfigError::validation(
            field,
            format!("invalid artifact prefix {value:?}"),
        ));
    }
    Ok(())
}

// ---- SQLite CRUD ----

fn decode_pipeline_row(
    row: &laravel::db::Row,
) -> Result<ReleasePipelineRecord, PipelineConfigError> {
    let id: String = row
        .try_get(0)
        .map_err(|err| PipelineConfigError::Database(err.to_string()))?;
    let config_json: String = row
        .try_get(1)
        .map_err(|err| PipelineConfigError::Database(err.to_string()))?;
    let updated_raw: String = row
        .try_get(2)
        .map_err(|err| PipelineConfigError::Database(err.to_string()))?;
    let pipeline: ReleasePipeline = serde_json::from_str(&config_json).map_err(|err| {
        PipelineConfigError::Database(format!("decode release_pipelines row {id:?}: {err}"))
    })?;
    let updated_at = db::parse_time(&updated_raw)
        .map_err(|err| PipelineConfigError::Database(err.to_string()))?;
    Ok(ReleasePipelineRecord {
        pipeline,
        updated_at,
    })
}

/// Lists all stored release pipelines ordered by `id ASC`.
pub async fn list_release_pipelines() -> Result<Vec<ReleasePipelineRecord>, PipelineConfigError> {
    let rows = db::sql(
        "SELECT id, config_json, updated_at
         FROM release_pipelines
         ORDER BY id ASC",
    )
    .map_err(|err| PipelineConfigError::Database(err.to_string()))?
    .select()
    .await
    .map_err(|err| PipelineConfigError::Database(err.to_string()))?;
    rows.iter().map(decode_pipeline_row).collect()
}

/// The name people see for a built-in Mac app.
#[must_use]
pub const fn builtin_display_name(app: ApprovedMacApp) -> &'static str {
    match app {
        ApprovedMacApp::ConnMac => "Conn for Mac",
        ApprovedMacApp::ConnServer => "Conn Server",
        ApprovedMacApp::Orbit => "Orbit",
        ApprovedMacApp::RemoteControl => "Orbit Remote Control",
    }
}

/// A Mac app the Hub delivers: a built-in one as it ships, or one as its release pipeline configures it.
#[derive(Debug, Clone)]
pub struct ManagedMacApp {
    /// What a node's agent installs it as.
    pub target: String,
    /// What its Tools are recorded under.
    pub package: String,
    pub builtin: Option<ApprovedMacApp>,
    /// The enabled pipeline that configures it.
    pub pipeline: Option<ReleasePipeline>,
}

impl ManagedMacApp {
    #[must_use]
    pub fn display_name(&self) -> Option<String> {
        self.pipeline
            .as_ref()
            .and_then(|pipeline| pipeline.display_name.clone())
            .or_else(|| self.builtin.map(|app| builtin_display_name(app).to_owned()))
    }

    fn is_of(&self, pipeline: &ReleasePipeline) -> bool {
        self.package == pipeline.effective_package() || self.target == pipeline.delivery_target()
    }
}

/// Every Mac app the Hub delivers under the enabled `pipelines`, in their order. A pipeline takes the place of the app
/// with its target or its package, and one with a disabled delivery removes it.
///
/// Enrolling a Tool and delivering to it both ask this, so a Tool is always enrolled where its app is delivered.
#[must_use]
pub fn managed_mac_apps(pipelines: &[ReleasePipeline]) -> Vec<ManagedMacApp> {
    let mut apps: Vec<ManagedMacApp> = ApprovedMacApp::ALL
        .iter()
        .map(|&app| ManagedMacApp {
            target: app.slug().to_owned(),
            package: app.slug().to_owned(),
            builtin: Some(app),
            pipeline: None,
        })
        .collect();
    for pipeline in pipelines {
        if pipeline.kind != PipelineKind::MacosApp {
            continue;
        }
        if pipeline.delivery.as_ref().is_some_and(|d| !d.enabled) {
            apps.retain(|app| !app.is_of(pipeline));
            continue;
        }
        if !pipeline
            .storage
            .as_ref()
            .is_some_and(|storage| storage.parsed_artifact_key().is_ok())
        {
            continue;
        }
        let configured = ManagedMacApp {
            target: pipeline.delivery_target().to_owned(),
            package: pipeline.effective_package().to_owned(),
            builtin: ApprovedMacApp::from_slug(pipeline.delivery_target()),
            pipeline: Some(pipeline.clone()),
        };
        match apps.iter_mut().find(|app| app.is_of(pipeline)) {
            Some(app) => *app = configured,
            None => apps.push(configured),
        }
    }
    apps
}

/// What a name for a Mac app stands for.
#[derive(Debug, Clone)]
pub enum MacAppLookup {
    /// This app, whose Tools are recorded under its package.
    Managed(Box<ManagedMacApp>),
    /// An app that is not delivered, because a pipeline disables it.
    Disabled,
    Unknown,
}

/// Finds the Mac app `name` stands for: its package, its target, or the id of an enabled pipeline that configures it.
#[must_use]
pub fn find_managed_mac_app(pipelines: &[ReleasePipeline], name: &str) -> MacAppLookup {
    let apps = managed_mac_apps(pipelines);
    let mut named = pipelines
        .iter()
        .filter(|pipeline| pipeline.kind == PipelineKind::MacosApp);
    let app = apps
        .iter()
        .find(|app| app.package == name)
        .or_else(|| apps.iter().find(|app| app.target == name))
        .or_else(|| {
            let pipeline = named.clone().find(|p| p.id.as_str() == name)?;
            apps.iter().find(|app| app.is_of(pipeline))
        });
    if let Some(app) = app {
        return MacAppLookup::Managed(Box::new(app.clone()));
    }
    let known = ApprovedMacApp::from_slug(name).is_some()
        || named.any(|pipeline| {
            [
                pipeline.effective_package(),
                pipeline.delivery_target(),
                pipeline.id.as_str(),
            ]
            .contains(&name)
        });
    if known {
        MacAppLookup::Disabled
    } else {
        MacAppLookup::Unknown
    }
}

/// Lists only enabled release pipelines ordered by `id ASC`.
pub async fn list_enabled_release_pipelines()
-> Result<Vec<ReleasePipelineRecord>, PipelineConfigError> {
    let rows = db::sql(
        "SELECT id, config_json, updated_at
         FROM release_pipelines
         WHERE enabled = 1
         ORDER BY id ASC",
    )
    .map_err(|err| PipelineConfigError::Database(err.to_string()))?
    .select()
    .await
    .map_err(|err| PipelineConfigError::Database(err.to_string()))?;
    rows.iter().map(decode_pipeline_row).collect()
}

/// Loads one release pipeline by `id`.
pub async fn get_release_pipeline(
    id: &str,
) -> Result<Option<ReleasePipelineRecord>, PipelineConfigError> {
    let row = db::sql(
        "SELECT id, config_json, updated_at
         FROM release_pipelines
         WHERE id = ?1",
    )
    .map_err(|err| PipelineConfigError::Database(err.to_string()))?
    .bind(id)
    .select_one()
    .await
    .map_err(|err| PipelineConfigError::Database(err.to_string()))?;
    row.as_ref().map(decode_pipeline_row).transpose()
}

/// Validates and upserts one release pipeline into SQLite.
pub async fn upsert_release_pipeline(
    pipeline: &ReleasePipeline,
) -> Result<ReleasePipelineRecord, PipelineConfigError> {
    pipeline.validate()?;
    let now = Utc::now();
    let config_json = serde_json::to_string(pipeline)
        .map_err(|err| PipelineConfigError::Database(format!("encode release pipeline: {err}")))?;
    let updated_at_str = db::ts(now);
    db::sql(
        "INSERT INTO release_pipelines (id, kind, enabled, repository, config_json, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(id) DO UPDATE SET
            kind = excluded.kind,
            enabled = excluded.enabled,
            repository = excluded.repository,
            config_json = excluded.config_json,
            updated_at = excluded.updated_at",
    )
    .map_err(|err| PipelineConfigError::Database(err.to_string()))?
    .bind(pipeline.id.as_str())
    .bind(pipeline.kind.as_str())
    .bind(i64::from(pipeline.enabled))
    .bind(&pipeline.source.repository)
    .bind(&config_json)
    .bind(&updated_at_str)
    .statement()
    .await
    .map_err(|err| PipelineConfigError::Database(err.to_string()))?;

    Ok(ReleasePipelineRecord {
        pipeline: pipeline.clone(),
        updated_at: now,
    })
}

/// Deletes a release pipeline by `id`. Returns `true` if a row was removed.
pub async fn delete_release_pipeline(id: &str) -> Result<bool, PipelineConfigError> {
    let deleted = db::sql("DELETE FROM release_pipelines WHERE id = ?1")
        .map_err(|err| PipelineConfigError::Database(err.to_string()))?
        .bind(id)
        .delete()
        .await
        .map_err(|err| PipelineConfigError::Database(err.to_string()))?;
    Ok(deleted > 0)
}

/// Parses, validates, and atomically upserts every pipeline declared in a `release-pipelines.toml`
/// document.
pub async fn import_release_pipelines_toml(
    raw_toml: &str,
) -> Result<ImportPipelinesSummary, PipelineConfigError> {
    import_pipelines(ReleasePipelinesFile::parse_toml(raw_toml)?).await
}

/// Atomically upserts every pipeline of a validated document.
async fn import_pipelines(
    file: ReleasePipelinesFile,
) -> Result<ImportPipelinesSummary, PipelineConfigError> {
    let now = Utc::now();
    let updated_at_str = db::ts(now);
    let mut serialized = Vec::with_capacity(file.pipelines.len());
    for pipeline in &file.pipelines {
        let json = serde_json::to_string(pipeline).map_err(|err| {
            PipelineConfigError::Database(format!("encode release pipeline: {err}"))
        })?;
        serialized.push((pipeline, json));
    }

    db::transaction(async |_| {
        for (pipeline, config_json) in &serialized {
            db::sql(
                "INSERT INTO release_pipelines (id, kind, enabled, repository, config_json, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(id) DO UPDATE SET
                    kind = excluded.kind,
                    enabled = excluded.enabled,
                    repository = excluded.repository,
                    config_json = excluded.config_json,
                    updated_at = excluded.updated_at",
            )?
            .bind(pipeline.id.as_str())
            .bind(pipeline.kind.as_str())
            .bind(i64::from(pipeline.enabled))
            .bind(&pipeline.source.repository)
            .bind(config_json)
            .bind(&updated_at_str)
            .statement()
            .await?;
        }
        Ok(())
    })
    .await
    .map_err(|err| PipelineConfigError::Database(err.to_string()))?;

    let pipeline_ids = file
        .pipelines
        .iter()
        .map(|p| p.id.as_str().to_owned())
        .collect();
    Ok(ImportPipelinesSummary {
        imported: file.pipelines.len(),
        pipeline_ids,
        canary_node_tags: file.rollout.canary_node_tags,
    })
}

/// Returns per-artifact `max_releases` overrides from stored `release_pipelines` rows
/// (`artifact_key -> max_releases`), conservatively merging duplicates with `.max()` so multiple
/// pipelines targeting the same `artifact_key` never weaken retention.
pub async fn max_releases_by_artifact() -> Result<BTreeMap<String, usize>, PipelineConfigError> {
    let records = list_release_pipelines().await?;
    let mut map: BTreeMap<String, usize> = BTreeMap::new();
    for record in records {
        if let Some(storage) = record.pipeline.storage
            && let Some(max_releases) = storage.max_releases
        {
            map.entry(storage.artifact_key)
                .and_modify(|existing| *existing = (*existing).max(max_releases))
                .or_insert(max_releases);
        }
    }
    Ok(map)
}

/// Maps a delivery `target_id` (stored in `tools.package` under `manager = "orbit"`) to its configured S3
/// [`ArtifactKey`] from `release_pipelines`, if any pipeline declares that delivery target.
pub async fn delivery_target_artifact_key(
    target_id: &str,
) -> Result<Option<ArtifactKey>, PipelineConfigError> {
    let records = list_release_pipelines().await?;
    for record in records {
        if let (Some(delivery), Some(storage)) = (record.pipeline.delivery, record.pipeline.storage)
            && delivery.target_id.as_str() == target_id
            && let Ok(key) = storage.parsed_artifact_key()
        {
            return Ok(Some(key));
        }
    }
    Ok(None)
}

/// Reads an optional `ORBIT_RELEASE_PIPELINES_CONFIG` file path and idempotently imports any
/// declared release pipelines into SQLite on Hub startup. Never panics or logs secrets.
pub async fn import_configured_file_on_startup() {
    let Ok(raw_path) = std::env::var(ENV_RELEASE_PIPELINES_CONFIG) else {
        return;
    };
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return;
    }
    import_file_from_path(Path::new(trimmed)).await;
}

/// Parses the file an operator manages. One written for an earlier release may name built-in targets by the names they had
/// then. Refusing it would drop what it configures, such as a disabled delivery, so those names are upgraded before
/// anything is saved, and the log asks the operator to correct them.
fn parse_managed_file(raw: &str) -> Result<ReleasePipelinesFile, PipelineConfigError> {
    let mut file = ReleasePipelinesFile::decode_toml(raw)?;
    for pipeline in &mut file.pipelines {
        for change in pipeline.upgrade_former_names() {
            tracing::warn!(
                pipeline = %pipeline.id,
                %change,
                "the release pipelines file names a built-in target by a former name; correct the file"
            );
        }
    }
    file.validate()?;
    Ok(file)
}

/// Imports a TOML release pipelines file from `path`, logging success or failure without panicking.
pub async fn import_file_from_path(path: &Path) -> Option<ImportPipelinesSummary> {
    let raw = match tokio::fs::read_to_string(path).await {
        Ok(content) => content,
        Err(err) => {
            tracing::warn!(
                path = %path.display(),
                error = %err,
                "could not read ORBIT_RELEASE_PIPELINES_CONFIG file; skipping startup import"
            );
            return None;
        }
    };
    let imported = match parse_managed_file(&raw) {
        Ok(file) => import_pipelines(file).await,
        Err(err) => Err(err),
    };
    match imported {
        Ok(summary) => {
            tracing::info!(
                path = %path.display(),
                imported = summary.imported,
                pipelines = ?summary.pipeline_ids,
                "imported release pipelines configuration on startup"
            );
            Some(summary)
        }
        Err(err) => {
            tracing::warn!(
                path = %path.display(),
                error = %err,
                "failed to import ORBIT_RELEASE_PIPELINES_CONFIG; keeping existing SQLite rows"
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use orbit_proto::state::KnownRoles;

    const SAMPLE_TOML: &str = r#"
schema = 1

[rollout]
canary_node_tags = ["canary-mac"]

[[pipelines]]
id = "acme-app"
kind = "macos_app"
enabled = true

[pipelines.source]
repository = "acme/desktop-app"
branch = "main"
workflow_path = ".github/workflows/release.yml"
gate_jobs = ["Required checks"]
build_job = "Build Acme unsigned app"
attest_job = "Attest Acme provenance"
verify_job = "Verify Acme provenance"
verify_steps = ["Verify build provenance attestation"]
verified_artifact_prefix = "acme-verified-app-arm64"
allowed_build_runner_labels = ["acme-mac-builder"]

[pipelines.signing]
target_id = "acme-app"
commit_plist_key = "AcmeSourceCommit"
[pipelines.signing.node_selector]
capability = "macos.app_sign"
platform = "macos"
tags = ["signing-pool"]

[pipelines.storage]
artifact_key = "macos/acme-app"
archive_filename = "acme-app-{commit}-macos-arm64.zip"
max_releases = 3

[pipelines.delivery]
enabled = true
target_id = "acme-app"
scope = "user_applications"
restart_if_running = true
[pipelines.delivery.node_selector]
capability = "macos.app_install"
platform = "macos"
tags = ["workstation"]

[[pipelines]]
id = "acme-ios"
kind = "ios_device"
enabled = false

[pipelines.source]
repository = "acme/mobile-app"
workflow_path = ".github/workflows/ios.yml"
build_job = "Build iOS unsigned"
attest_job = "Attest iOS provenance"
verify_job = "Verify iOS provenance"
verify_steps = ["Verify build provenance attestation"]
verified_artifact_prefix = "acme-verified-ios-arm64"

[pipelines.ios_delivery]
target_id = "acme-ios"
device_alias = "qa-phone"
cooldown_secs = 600
debounce_secs = 90
debounce_max_wait_secs = 240
[pipelines.ios_delivery.node_selector]
capability = "macos.ios_install"
names = ["signing-mac"]
"#;

    #[test]
    fn parses_valid_release_pipelines_toml_and_renders_archive_filename() {
        let file = ReleasePipelinesFile::parse_toml(SAMPLE_TOML).expect("valid TOML");
        assert_eq!(file.schema, 1);
        assert_eq!(file.rollout.canary_node_tags, vec!["canary-mac"]);
        assert_eq!(file.pipelines.len(), 2);

        let app = &file.pipelines[0];
        assert_eq!(app.id.as_str(), "acme-app");
        assert_eq!(app.package, None);
        assert_eq!(app.display_name, None);
        assert_eq!(app.effective_package(), "acme-app");
        assert_eq!(app.kind, PipelineKind::MacosApp);
        assert!(app.enabled);
        assert_eq!(app.source.repository, "acme/desktop-app");
        assert_eq!(app.source.branch, "main");
        assert!(app.source.build_job_implies_signing_intent);
        assert!(app.source.build_after_checks_verdict);

        let storage = app.storage.as_ref().expect("storage");
        let sha = "a".repeat(40);
        let rendered = render_archive_filename(&storage.archive_filename, &sha).expect("render");
        assert_eq!(rendered, format!("acme-app-{sha}-macos-arm64.zip"));
    }

    #[test]
    fn rejects_unknown_fields_secrets_and_invalid_pipeline_constraints() {
        // Unknown fields (e.g., Team ID, entitlements, UDID, local path) are rejected.
        let with_secret = format!("{SAMPLE_TOML}\n[extra]\nteam_id = \"TEAM123456\"\n");
        assert!(matches!(
            ReleasePipelinesFile::parse_toml(&with_secret),
            Err(PipelineConfigError::Validation { .. })
        ));

        let with_signing_path = SAMPLE_TOML.replace(
            "commit_plist_key = \"AcmeSourceCommit\"",
            "commit_plist_key = \"AcmeSourceCommit\"\napp_path = \"/Applications/Acme.app\"",
        );
        assert!(matches!(
            ReleasePipelinesFile::parse_toml(&with_signing_path),
            Err(PipelineConfigError::Validation { .. })
        ));

        // Wrong schema version.
        let bad_schema = SAMPLE_TOML.replace("schema = 1", "schema = 2");
        assert!(matches!(
            ReleasePipelinesFile::parse_toml(&bad_schema),
            Err(PipelineConfigError::Validation { .. })
        ));

        // Invalid repository slug.
        let bad_repo = SAMPLE_TOML.replace("acme/desktop-app", "https://github.com/acme/desktop");
        assert!(matches!(
            ReleasePipelinesFile::parse_toml(&bad_repo),
            Err(PipelineConfigError::Validation { .. })
        ));

        // Unsafe archive filename (path traversal, slash, non-.zip).
        for bad_name in [
            "../escape.zip",
            "dir/acme-app.zip",
            "acme-app.tar.gz",
            ".hidden.zip",
        ] {
            let bad = SAMPLE_TOML.replace("acme-app-{commit}-macos-arm64.zip", bad_name);
            assert!(
                matches!(
                    ReleasePipelinesFile::parse_toml(&bad),
                    Err(PipelineConfigError::Validation { .. })
                ),
                "expected rejection for archive_filename={bad_name:?}"
            );
        }

        // Invalid artifact_key.
        let bad_key = SAMPLE_TOML.replace("macos/acme-app", "../bad/key");
        assert!(matches!(
            ReleasePipelinesFile::parse_toml(&bad_key),
            Err(PipelineConfigError::Validation { .. })
        ));

        // max_releases == 0.
        let bad_max = SAMPLE_TOML.replace("max_releases = 3", "max_releases = 0");
        assert!(matches!(
            ReleasePipelinesFile::parse_toml(&bad_max),
            Err(PipelineConfigError::Validation { .. })
        ));

        // Missing signing/storage for macos_app.
        let missing_storage = r#"
schema = 1
[[pipelines]]
id = "acme-app"
kind = "macos_app"
[pipelines.source]
repository = "acme/desktop-app"
workflow_path = ".github/workflows/ci.yml"
build_job = "Build"
attest_job = "Attest"
verify_job = "Verify"
verified_artifact_prefix = "acme-verified"
[pipelines.signing]
target_id = "acme-app"
"#;
        assert!(matches!(
            ReleasePipelinesFile::parse_toml(missing_storage),
            Err(PipelineConfigError::Validation { .. })
        ));

        // Missing ios_delivery for ios_device.
        let missing_ios = r#"
schema = 1
[[pipelines]]
id = "acme-ios"
kind = "ios_device"
[pipelines.source]
repository = "acme/mobile-app"
workflow_path = ".github/workflows/ios.yml"
build_job = "Build"
attest_job = "Attest"
verify_job = "Verify"
verified_artifact_prefix = "acme-ios"
"#;
        assert!(matches!(
            ReleasePipelinesFile::parse_toml(missing_ios),
            Err(PipelineConfigError::Validation { .. })
        ));

        // Missing signing.identifier for macos_binary fails fast on validation.
        let missing_binary_identifier = r#"
schema = 1
[[pipelines]]
id = "acme-cli"
kind = "macos_binary"
[pipelines.source]
repository = "acme/cli"
workflow_path = ".github/workflows/ci.yml"
build_job = "Build CLI"
attest_job = "Attest CLI"
verify_job = "Verify CLI"
verify_steps = ["Verify build provenance attestation"]
verified_artifact_prefix = "acme-cli-verified"
[pipelines.signing]
target_id = "acme-cli"
[pipelines.storage]
artifact_key = "macos/acme-cli"
archive_filename = "acme-cli.zip"
"#;
        assert!(matches!(
            ReleasePipelinesFile::parse_toml(missing_binary_identifier),
            Err(PipelineConfigError::Validation { field, .. }) if field == "signing.identifier"
        ));

        // Duplicate pipeline IDs rejected.
        let duplicate = format!(
            "{SAMPLE_TOML}\n[[pipelines]]\nid = \"acme-app\"\nkind = \"ios_device\"\n[pipelines.source]\nrepository = \"acme/other\"\nworkflow_path = \".github/workflows/ios.yml\"\nbuild_job = \"B\"\nattest_job = \"A\"\nverify_job = \"V\"\nverify_steps = [\"Verify\"]\nverified_artifact_prefix = \"p\"\n[pipelines.ios_delivery]\ntarget_id = \"acme-app\"\ndevice_alias = \"dev\"\n"
        );
        assert!(matches!(
            ReleasePipelinesFile::parse_toml(&duplicate),
            Err(PipelineConfigError::Validation { .. })
        ));
    }

    #[test]
    fn node_selector_matches_platform_capability_names_and_tags() {
        let node = db::Node {
            id: crate::node_id::NodeId::new(),
            name: "workstation-mac".into(),
            host: "10.44.0.20".into(),
            version: None,
            created_at: Utc::now(),
            roles: vec![],
            nats_key: None,
            seal_key: None,
            platform: "macos".into(),
            wireguard_public_key: None,
            wireguard_ip: Some("10.44.0.20".into()),
            lan_ip: None,
            dns_server_override: None,
            login_user: None,
            agent: true,
            settings: orbit_proto::RoleSettings::default(),
            offline_since: None,
            tags: vec!["workstation".into(), "canary-mac".into()],
            firewall: Default::default(),
        };
        let known = KnownRoles {
            known_roles: None,
            capabilities: vec!["macos.app_install".into()],
            apple_signing_team_id: None,
            apple_signing_targets: vec![],
            app_install_targets: vec!["acme-app".into()],
            ios_delivery_targets: Default::default(),
        };

        let matching = NodeSelector {
            capability: Some("macos.app_install".into()),
            platform: Some("macos".into()),
            names: vec!["workstation-mac".into()],
            tags: vec!["workstation".into()],
        };
        assert!(matching.matches(&node, &known));

        let wrong_tag = NodeSelector {
            tags: vec!["production".into()],
            ..matching.clone()
        };
        assert!(!wrong_tag.matches(&node, &known));

        let wrong_name = NodeSelector {
            names: vec!["signing-mac".into()],
            ..matching.clone()
        };
        assert!(!wrong_name.matches(&node, &known));

        let missing_cap = NodeSelector {
            capability: Some("macos.app_sign".into()),
            ..matching
        };
        assert!(!missing_cap.matches(&node, &known));
    }

    #[laravel::test(app = crate::testing::testing)]
    async fn sqlite_crud_startup_import_and_node_tags_round_trip(_app: laravel::Application) {
        // 1. Idempotent startup import from TOML file.
        let dir = tempfile::tempdir().expect("tempdir");
        let cfg_path = dir.path().join("release-pipelines.toml");
        tokio::fs::write(&cfg_path, SAMPLE_TOML)
            .await
            .expect("write config");

        let first = import_file_from_path(&cfg_path)
            .await
            .expect("first import");
        assert_eq!(first.imported, 2);
        assert_eq!(first.pipeline_ids, vec!["acme-app", "acme-ios"]);

        let second = import_file_from_path(&cfg_path)
            .await
            .expect("second idempotent import");
        assert_eq!(second.imported, 2);

        let all = list_release_pipelines().await.expect("list all");
        assert_eq!(all.len(), 2);
        let enabled = list_enabled_release_pipelines()
            .await
            .expect("list enabled");
        assert_eq!(enabled.len(), 1);
        assert_eq!(enabled[0].pipeline.id.as_str(), "acme-app");

        // 2. Lookup retention & delivery artifact key mappings.
        let retentions = max_releases_by_artifact().await.expect("retentions");
        assert_eq!(retentions.get("macos/acme-app"), Some(&3));
        assert_eq!(
            delivery_target_artifact_key("acme-app")
                .await
                .expect("delivery target lookup")
                .map(|k| k.as_str().to_owned())
                .as_deref(),
            Some("macos/acme-app")
        );

        // 3. Upsert update + delete.
        let mut updated = get_release_pipeline("acme-app")
            .await
            .expect("get")
            .expect("exists")
            .pipeline;
        updated.enabled = false;
        upsert_release_pipeline(&updated).await.expect("upsert");
        assert!(
            list_enabled_release_pipelines()
                .await
                .expect("enabled empty")
                .is_empty()
        );
        assert!(delete_release_pipeline("acme-ios").await.expect("delete"));
        assert!(!delete_release_pipeline("acme-ios").await.expect("delete 2"));

        // 4. Node tags persistence + validation.
        db::insert_node("workstation-mac", "10.44.0.21", &[], Utc::now())
            .await
            .expect("insert node");
        db::node_settings::set_tags(
            "workstation-mac",
            &["workstation".into(), "canary-mac".into()],
        )
        .await
        .expect("set tags");
        let node = db::get_node("workstation-mac")
            .await
            .expect("get node")
            .expect("node exists");
        assert_eq!(node.tags, vec!["workstation", "canary-mac"]);
        assert!(validate_node_tags(&["INVALID_TAG".into()]).is_err());

        // 5. Duplicate storage.artifact_key rows merge max_releases conservatively via max().
        let dup_retention_toml = r#"
schema = 1
[[pipelines]]
id = "shared-first"
kind = "macos_binary"
[pipelines.source]
repository = "acme/cli"
workflow_path = ".github/workflows/ci.yml"
build_job = "Build"
attest_job = "Attest"
verify_job = "Verify"
verify_steps = ["Verify"]
verified_artifact_prefix = "shared-a"
[pipelines.signing]
target_id = "shared-first"
identifier = "com.example.shared"
[pipelines.storage]
artifact_key = "macos/shared-cli"
archive_filename = "shared.zip"
max_releases = 5

[[pipelines]]
id = "shared-second"
kind = "macos_binary"
[pipelines.source]
repository = "acme/cli"
workflow_path = ".github/workflows/ci.yml"
build_job = "Build"
attest_job = "Attest"
verify_job = "Verify"
verify_steps = ["Verify"]
verified_artifact_prefix = "shared-b"
[pipelines.signing]
target_id = "shared-second"
identifier = "com.example.shared"
[pipelines.storage]
artifact_key = "macos/shared-cli"
archive_filename = "shared.zip"
max_releases = 1
"#;
        import_release_pipelines_toml(dup_retention_toml)
            .await
            .expect("import duplicate artifact_key pipelines");
        let merged = max_releases_by_artifact().await.expect("merged retention");
        assert_eq!(
            merged.get("macos/shared-cli"),
            Some(&5),
            "later pipeline with smaller max_releases must not weaken retention"
        );
    }

    #[test]
    fn validates_optional_logical_package_and_display_name() {
        let with_meta = SAMPLE_TOML.replace(
            "id = \"acme-app\"\nkind = \"macos_app\"",
            "id = \"acme-app\"\nkind = \"macos_app\"\npackage = \"acme-suite\"\ndisplay_name = \"Acme Suite\"",
        );
        let parsed = ReleasePipelinesFile::parse_toml(&with_meta).expect("valid package/name");
        let app = &parsed.pipelines[0];
        assert_eq!(app.package.as_deref(), Some("acme-suite"));
        assert_eq!(app.display_name.as_deref(), Some("Acme Suite"));
        assert_eq!(app.effective_package(), "acme-suite");
        // Second pipeline omits both fields and keeps backward-compatible fallback to `id`.
        let ios = &parsed.pipelines[1];
        assert_eq!(ios.package, None);
        assert_eq!(ios.display_name, None);
        assert_eq!(ios.effective_package(), "acme-ios");

        for bad_pkg in ["", "../escape", "UPPER", "has space", ".leading-dot"] {
            let bad = SAMPLE_TOML.replace(
                "id = \"acme-app\"\nkind = \"macos_app\"",
                &format!("id = \"acme-app\"\nkind = \"macos_app\"\npackage = {bad_pkg:?}"),
            );
            assert!(
                matches!(
                    ReleasePipelinesFile::parse_toml(&bad),
                    Err(PipelineConfigError::Validation { field, .. }) if field == "package"
                ),
                "expected rejection for package={bad_pkg:?}"
            );
        }

        let too_long = "A".repeat(MAX_PIPELINE_DISPLAY_NAME_BYTES + 1);
        for bad_name in [
            "",
            "   ",
            "Line1\nLine2",
            "Null\u{0}Byte",
            too_long.as_str(),
        ] {
            let mut candidate = app.clone();
            candidate.display_name = Some(bad_name.to_owned());
            assert!(
                matches!(
                    candidate.validate(),
                    Err(PipelineConfigError::Validation { field, .. }) if field == "display_name"
                ),
                "expected rejection for display_name={bad_name:?}"
            );
        }
    }

    /// A pipeline as an earlier release accepted it, with the names that release used.
    fn former(
        id: &str,
        kind: &str,
        package: Option<&str>,
        signing: &str,
        delivery: Option<&str>,
    ) -> ReleasePipeline {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "kind": kind,
            "package": package,
            "source": {
                "repository": "acme/desktop-app",
                "workflow_path": ".github/workflows/release.yml",
                "gate_jobs": ["Required checks"],
                "build_job": "Build",
                "attest_job": "Attest",
                "verify_job": "Verify",
                "verify_steps": ["Verify"],
                "verified_artifact_prefix": "verified"
            },
            "signing": {
                "target_id": signing,
                "identifier": (kind == "macos_binary").then_some("com.example.tool")
            },
            "storage": {"artifact_key": "macos/acme-app", "archive_filename": "acme.zip"},
            "delivery": delivery.map(|target| serde_json::json!({"target_id": target}))
        }))
        .expect("pipeline")
    }

    /// A name a built-in had before is refused in every field, and upgraded where an earlier release accepted it. An id
    /// stays, and stands for the built-in's present name where it is all a pipeline says. Any other name is the operator's:
    /// what is recorded under it stays under it.
    #[test]
    fn former_names_of_built_in_targets_are_refused_and_upgraded() {
        // id, package, signing target, delivery target; the fields that change; the package and the app it installs.
        for (id, package, signing, delivery, changes, present) in [
            (
                "commander",
                Some("commander"),
                "conn",
                Some("commander"),
                2,
                ("conn", "conn"),
            ),
            (
                "commander",
                None,
                "conn_gpui",
                Some("conn"),
                1,
                ("conn", "conn"),
            ),
            (
                "station",
                None,
                "station",
                Some("station"),
                2,
                ("conn_server", "conn_server"),
            ),
            (
                "station",
                Some("station"),
                "station",
                None,
                2,
                ("conn_server", "conn_server"),
            ),
            (
                "server-mac",
                None,
                "server-mac",
                Some("station"),
                1,
                ("server-mac", "conn_server"),
            ),
            (
                "override",
                Some("custom"),
                "acme-app",
                Some("station"),
                1,
                ("custom", "conn_server"),
            ),
            (
                "acme-app",
                Some("station"),
                "acme-app",
                None,
                1,
                ("conn_server", "acme-app"),
            ),
        ] {
            let mut pipeline = former(id, "macos_app", package, signing, delivery);
            assert!(
                matches!(
                    pipeline.validate(),
                    Err(PipelineConfigError::Validation { .. })
                ),
                "{id}"
            );
            assert_eq!(pipeline.upgrade_former_names().len(), changes, "{id}");
            pipeline.validate().expect(id);
            assert_eq!(pipeline.id.as_str(), id);
            assert_eq!(
                (pipeline.effective_package(), pipeline.delivery_target()),
                present,
                "{id}"
            );
            assert!(pipeline.upgrade_former_names().is_empty(), "{id}");
        }
        let mut binary = former("agent-mac", "macos_binary", None, "darwin_technician", None);
        assert!(binary.validate().is_err());
        assert_eq!(binary.upgrade_former_names().len(), 1);
        assert_eq!(binary.signing.expect("signing").target_id, "darwin_agent");

        // Present names, an operator's own id and a target of another kind stay as they are.
        for (id, package, delivery, present) in [
            ("commander", None, Some("conn"), ("conn", "conn")),
            ("commander", None, None, ("conn", "conn")),
            ("station", None, None, ("conn_server", "conn_server")),
            ("conn", None, None, ("conn", "conn")),
            (
                "server-mac",
                None,
                Some("conn_server"),
                ("server-mac", "conn_server"),
            ),
            (
                "server-next",
                Some("server-mac"),
                Some("conn_server"),
                ("server-mac", "conn_server"),
            ),
            ("acme-app", None, None, ("acme-app", "acme-app")),
        ] {
            let mut pipeline = former(id, "macos_app", package, "acme-app", delivery);
            assert!(pipeline.upgrade_former_names().is_empty(), "{id}");
            pipeline.validate().expect(id);
            assert_eq!(
                (pipeline.effective_package(), pipeline.delivery_target()),
                present,
                "{id}"
            );
        }
        let phone = former("commander", "ios_device", None, "acme-app", None);
        assert!(phone.former_names().is_empty());
        assert_eq!(phone.effective_package(), "commander");
    }

    /// A name finds the very app that is delivered, under the package its deliveries look for.
    #[test]
    fn a_name_finds_the_app_its_pipeline_has_delivered() {
        let found =
            |pipelines: &[ReleasePipeline], name: &str| match find_managed_mac_app(pipelines, name)
            {
                MacAppLookup::Managed(app) => {
                    let delivered = managed_mac_apps(pipelines);
                    assert_eq!(
                        delivered
                            .iter()
                            .filter(|d| d.package == app.package)
                            .count(),
                        1,
                        "{name}"
                    );
                    format!("{} as {}", app.target, app.package)
                }
                MacAppLookup::Disabled => "disabled".to_owned(),
                MacAppLookup::Unknown => "unknown".to_owned(),
            };
        let pipeline =
            |id, package, delivery| former(id, "macos_app", package, "acme-app", delivery);
        let disabled = |mut pipeline: ReleasePipeline| {
            pipeline.delivery.as_mut().expect("delivery").enabled = false;
            pipeline
        };

        assert_eq!(found(&[], "conn_server"), "conn_server as conn_server");
        for name in ["station", "commander", "server-mac"] {
            assert_eq!(found(&[], name), "unknown", "{name}");
        }
        // Without a delivery section the target follows from the id, and each name leads to the one package.
        for config in [
            pipeline("station", Some("server-mac"), None),
            pipeline("station", Some("server-mac"), Some("conn_server")),
        ] {
            for name in ["conn_server", "server-mac", "station"] {
                assert_eq!(
                    found(std::slice::from_ref(&config), name),
                    "conn_server as server-mac",
                    "{name}"
                );
            }
            assert_eq!(managed_mac_apps(&[config]).len(), ApprovedMacApp::ALL.len());
        }
        let config = [pipeline("commander", None, None)];
        for name in ["conn", "commander"] {
            assert_eq!(found(&config, name), "conn as conn", "{name}");
        }
        // Of two pipelines for one app the later one is delivered, whichever of them a name is of.
        let config = [
            pipeline("server-a", None, Some("conn_server")),
            pipeline("server-b", None, Some("conn_server")),
        ];
        for name in ["conn_server", "server-a", "server-b"] {
            assert_eq!(found(&config, name), "conn_server as server-b", "{name}");
        }
        // A disabled delivery takes the app away under all its names, and no other app.
        let config = [disabled(pipeline(
            "override",
            Some("custom"),
            Some("conn_server"),
        ))];
        for name in ["conn_server", "override", "custom"] {
            assert_eq!(found(&config, name), "disabled", "{name}");
        }
        assert_eq!(found(&config, "conn"), "conn as conn");
        let config = [disabled(pipeline(
            "station",
            Some("server-mac"),
            Some("conn_server"),
        ))];
        for name in ["conn_server", "station", "server-mac"] {
            assert_eq!(found(&config, name), "disabled", "{name}");
        }
    }
}
