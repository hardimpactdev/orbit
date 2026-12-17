//! Max-`N` (default 5) retention pruner for both UpCloud S3 release storage and Hub local
//! retained signing directories.
//!
//! For each `artifact_key`, constructs a **Protected Pin Set `P`** (open operations, node
//! installed/desired/rollback revisions & digests, newly published revision, pinned CEF runtime,
//! and caller-supplied extra pins), unions it with the top-`N` verified unpruned publications
//! ordered by `(published_at DESC, id DESC)` to form `Keep Set K = P ∪ Top-N`, and prunes older
//! revisions beyond the 10-minute grace window:
//! - In S3: deletes `manifest.json` FIRST, then `.sha256`, then the archive, and records
//!   `pruned_at` in `release_publications`.
//! - On Hub local disk: delegates to [`crate::macos_signing::prune_retained`] using `openat(...,
//!   O_NOFOLLOW)` + owner-UID + `0700` hygiene while preserving `operations` and
//!   `operation_idempotency_keys` per ADR 0229.
//!
//! All pruning errors are collected and logged without ever failing or pausing Gateway/Fleet/
//! Signing/Polar automation.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use orbit_proto::macos_signing::{CEF_PLATFORM, CEF_VERSION, is_valid_source_commit};
use serde::Serialize;
use serde_json::Value;
use uuid::Uuid;

use crate::db;
use crate::macos_signing::{LocalPrunePolicy, LocalPruneReport, prune_retained};

use super::ArtifactKey;
use super::config::{self, DEFAULT_MAX_RELEASES_PER_ARTIFACT, ReleaseStorageConfig};
use super::s3::{ListedObject, S3Client};

/// Default grace window before an unpinned release outside Top-N may be deleted (10 minutes).
pub const DEFAULT_PRUNE_GRACE_WINDOW: Duration = Duration::from_secs(10 * 60);

/// Caller-supplied options for one prune pass.
#[derive(Debug, Clone)]
pub struct PruneOptions<'a> {
    /// Optional Hub local retained signing directory root (`<db_dir>/macos-signing-retained`).
    pub local_storage_root: Option<&'a Path>,
    /// Optional artifact keys to prune (defaults to all known macOS keys + any active keys in DB).
    pub artifact_keys: Option<Vec<ArtifactKey>>,
    /// Newly published `(artifact_key, revision)` that MUST stay in the Protected Pin Set `P`.
    pub newly_published: Option<(ArtifactKey, String)>,
    /// Extra pinned revisions per artifact key (e.g. pinned `CEF_VERSION/CEF_PLATFORM`).
    pub extra_pins: BTreeMap<String, BTreeSet<String>>,
    /// Override for `max_releases_per_artifact` (defaults to DB config or 5).
    pub max_releases_override: Option<usize>,
    /// Grace window protecting recently uploaded or retained entries (defaults to 10 minutes).
    pub grace_window: Duration,
    /// Reference UTC clock (defaults to `Utc::now()`; injectable for deterministic tests).
    pub now: DateTime<Utc>,
}

impl Default for PruneOptions<'_> {
    fn default() -> Self {
        Self {
            local_storage_root: None,
            artifact_keys: None,
            newly_published: None,
            extra_pins: BTreeMap::new(),
            max_releases_override: None,
            grace_window: DEFAULT_PRUNE_GRACE_WINDOW,
            now: Utc::now(),
        }
    }
}

/// Summary of pruning one `artifact_key` in S3.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ArtifactPruneSummary {
    pub artifact_key: String,
    pub max_releases: usize,
    pub pinned_revisions: Vec<String>,
    pub kept_revisions: Vec<String>,
    pub pruned_s3_revisions: Vec<String>,
    pub pruned_s3_objects: usize,
    pub skipped_grace_revisions: Vec<String>,
}

/// Full report returned by a combined S3 + Hub local disk retention prune run.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct PruneReport {
    pub s3_configured: bool,
    pub max_releases_per_artifact: usize,
    pub artifacts: Vec<ArtifactPruneSummary>,
    pub pruned_local_dirs: Vec<String>,
    pub kept_local_dirs: usize,
    pub skipped_local_grace_dirs: usize,
    pub errors: Vec<String>,
}

/// Protected Pin Set `P` collected from live SQLite state and caller pins.
#[derive(Debug, Default)]
pub(crate) struct ProtectedPins {
    /// Revisions protected across all artifact keys (e.g., 40-hex commits from nodes/ops/tools).
    pub global_revisions: BTreeSet<String>,
    /// Artifact-scoped protected revisions (`artifact_key -> {revision}`).
    pub scoped_revisions: BTreeMap<String, BTreeSet<String>>,
    /// Protected archive SHA-256 digests referenced by tools/nodes/operations.
    pub archive_sha256s: BTreeSet<String>,
    /// Open `operations.id` values whose local retained directories must NEVER be removed.
    pub open_operation_ids: BTreeSet<Uuid>,
}

impl ProtectedPins {
    fn revisions_for(&self, artifact_key: &str) -> BTreeSet<String> {
        let mut set = self.global_revisions.clone();
        if let Some(scoped) = self.scoped_revisions.get(artifact_key) {
            set.extend(scoped.iter().cloned());
        }
        set
    }

    fn insert_scoped(&mut self, artifact_key: &str, revision: impl Into<String>) {
        self.scoped_revisions
            .entry(artifact_key.to_owned())
            .or_default()
            .insert(revision.into());
    }
}

/// Executes a full max-`N` retention prune pass across S3 (when configured) and Hub local retained
/// signing directories (when `local_storage_root` is provided).
///
/// Errors in S3 or individual directories are recorded in [`PruneReport::errors`] and logged rather
/// than failing the call, ensuring pruning never breaks or pauses release automation.
pub async fn run_prune(http: Option<&reqwest::Client>, options: &PruneOptions<'_>) -> PruneReport {
    let loaded_config = match config::load_config().await {
        Ok(cfg) => cfg,
        Err(err) => {
            let mut report = PruneReport {
                s3_configured: false,
                max_releases_per_artifact: options
                    .max_releases_override
                    .unwrap_or(DEFAULT_MAX_RELEASES_PER_ARTIFACT as usize)
                    .max(1),
                ..PruneReport::default()
            };
            report
                .errors
                .push(format!("load release storage config: {err}"));
            // Even if S3 config failed to load, still attempt local disk prune below.
            prune_local_with_pins(&mut report, options, &BTreeMap::new()).await;
            return report;
        }
    };

    run_prune_with_config(loaded_config.as_ref(), http, options).await
}

/// Same as [`run_prune`] with an already-loaded optional [`ReleaseStorageConfig`].
pub async fn run_prune_with_config(
    storage_config: Option<&ReleaseStorageConfig>,
    http: Option<&reqwest::Client>,
    options: &PruneOptions<'_>,
) -> PruneReport {
    let max_releases = options
        .max_releases_override
        .or_else(|| storage_config.map(|c| c.max_releases_per_artifact))
        .unwrap_or(DEFAULT_MAX_RELEASES_PER_ARTIFACT as usize)
        .max(1);

    let mut report = PruneReport {
        s3_configured: storage_config.is_some(),
        max_releases_per_artifact: max_releases,
        ..PruneReport::default()
    };

    let mut pins = collect_protected_pins(options, &mut report.errors).await;

    // Resolve target artifact keys.
    let artifact_keys = resolve_artifact_keys(options, &mut report.errors).await;

    // Map of `artifact_key -> Keep Set K` built from `P ∪ Top-N(release_publications)`.
    let mut keep_sets_by_artifact: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();

    for key in &artifact_keys {
        let key_str = key.as_str();
        let active_rows = match config::list_active_publications(&key_str).await {
            Ok(rows) => rows,
            Err(err) => {
                report
                    .errors
                    .push(format!("list active publications for {key_str}: {err}"));
                Vec::new()
            }
        };

        // Any active publication whose archive_sha256 is referenced by a node/tool enters P.
        for row in &active_rows {
            if pins.archive_sha256s.contains(&row.archive_sha256) {
                pins.insert_scoped(&key_str, row.revision.clone());
            }
        }

        let pinned_for_key = pins.revisions_for(&key_str);
        let mut keep_set = pinned_for_key.clone();

        // Top-N verified unpruned rows in `release_publications` ordered by `(published_at DESC, id DESC)`.
        for row in active_rows.iter().take(max_releases) {
            keep_set.insert(row.revision.clone());
        }

        let mut summary = ArtifactPruneSummary {
            artifact_key: key_str.clone(),
            max_releases,
            pinned_revisions: pinned_for_key.into_iter().collect(),
            kept_revisions: keep_set.iter().cloned().collect(),
            ..ArtifactPruneSummary::default()
        };

        if let (Some(cfg), Some(client)) = (storage_config, http) {
            let s3 = cfg.s3(client);
            prune_s3_artifact(
                &s3,
                key,
                &keep_set,
                &active_rows,
                options.grace_window,
                options.now,
                &mut summary,
                &mut report.errors,
            )
            .await;
        }

        keep_sets_by_artifact.insert(key_str, keep_set);
        report.artifacts.push(summary);
    }

    // Always prune Hub local retained signing directories when `local_storage_root` is provided,
    // even if S3 storage is not yet configured!
    if let Some(local_root) = options.local_storage_root {
        let policy = LocalPrunePolicy {
            max_releases_per_artifact: max_releases,
            grace_window: options.grace_window,
            now: options.now,
            protected_global_revisions: pins.global_revisions,
            protected_scoped_revisions: pins.scoped_revisions,
            protected_sha256s: pins.archive_sha256s,
            protected_operation_ids: pins.open_operation_ids,
            keep_revisions_by_artifact: keep_sets_by_artifact,
        };
        let local_root_buf = local_root.to_path_buf();
        match tokio::task::spawn_blocking(move || prune_retained(&local_root_buf, &policy)).await {
            Ok(Ok(local_report)) => apply_local_report(&mut report, local_report),
            Ok(Err(err)) => {
                report
                    .errors
                    .push(format!("local retained storage prune failed: {err}"));
            }
            Err(err) => {
                report
                    .errors
                    .push(format!("local retained storage prune task panicked: {err}"));
            }
        }
    }

    report
}

async fn prune_local_with_pins(
    report: &mut PruneReport,
    options: &PruneOptions<'_>,
    keep_sets: &BTreeMap<String, BTreeSet<String>>,
) {
    let Some(local_root) = options.local_storage_root else {
        return;
    };
    let pins = collect_protected_pins(options, &mut report.errors).await;
    let policy = LocalPrunePolicy {
        max_releases_per_artifact: report.max_releases_per_artifact,
        grace_window: options.grace_window,
        now: options.now,
        protected_global_revisions: pins.global_revisions,
        protected_scoped_revisions: pins.scoped_revisions,
        protected_sha256s: pins.archive_sha256s,
        protected_operation_ids: pins.open_operation_ids,
        keep_revisions_by_artifact: keep_sets.clone(),
    };
    let local_root_buf = local_root.to_path_buf();
    match tokio::task::spawn_blocking(move || prune_retained(&local_root_buf, &policy)).await {
        Ok(Ok(local_report)) => apply_local_report(report, local_report),
        Ok(Err(err)) => report
            .errors
            .push(format!("local retained storage prune failed: {err}")),
        Err(err) => report
            .errors
            .push(format!("local retained storage prune task panicked: {err}")),
    }
}

fn apply_local_report(report: &mut PruneReport, local: LocalPruneReport) {
    report.pruned_local_dirs = local.pruned_operation_ids;
    report.kept_local_dirs = local.kept_dirs;
    report.skipped_local_grace_dirs = local.skipped_grace_dirs;
    report.errors.extend(local.errors);
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper threads S3 client, keep set, ledger rows, grace window, and output accumulators"
)]
async fn prune_s3_artifact(
    s3: &S3Client<'_>,
    artifact_key: &ArtifactKey,
    keep_set: &BTreeSet<String>,
    active_rows: &[config::PublicationRecord],
    grace_window: Duration,
    now: DateTime<Utc>,
    summary: &mut ArtifactPruneSummary,
    errors: &mut Vec<String>,
) {
    let key_str = artifact_key.as_str();
    let list_prefix = format!("{key_str}/");
    let listed = match s3.list_objects_v2(&list_prefix).await {
        Ok(objs) => objs,
        Err(err) => {
            errors.push(format!("S3 list_objects_v2({list_prefix}) failed: {err}"));
            return;
        }
    };

    let ledger_published_at: BTreeMap<&str, DateTime<Utc>> = active_rows
        .iter()
        .map(|r| (r.revision.as_str(), r.published_at))
        .collect();

    let mut by_revision: BTreeMap<String, Vec<ListedObject>> = BTreeMap::new();
    for obj in listed {
        if let Some(revision) = artifact_key.revision_from_object_key(&obj.key) {
            by_revision.entry(revision).or_default().push(obj);
        }
    }

    let grace_delta = TimeDelta::from_std(grace_window).unwrap_or_else(|_| TimeDelta::minutes(10));
    let cutoff = now - grace_delta;

    for (revision, mut objects) in by_revision {
        if keep_set.contains(&revision) {
            continue;
        }

        // Determine newest timestamp among the revision's S3 objects and ledger record.
        // Fail safe: if NO timestamp is available, treat as inside the grace window.
        let newest_ts = objects
            .iter()
            .filter_map(|o| o.last_modified)
            .chain(ledger_published_at.get(revision.as_str()).copied())
            .max();
        let Some(newest_ts) = newest_ts else {
            summary.skipped_grace_revisions.push(revision);
            continue;
        };
        if newest_ts > cutoff {
            summary.skipped_grace_revisions.push(revision);
            continue;
        }

        // Strict reverse-commit delete order:
        // 1. manifest.json FIRST
        // 2. *.sha256 sidecars SECOND
        // 3. archive and any remaining files LAST
        objects.sort_by(|a, b| {
            delete_order_rank(&a.key)
                .cmp(&delete_order_rank(&b.key))
                .then_with(|| a.key.cmp(&b.key))
        });

        let mut all_deleted = true;
        let mut deleted_count = 0usize;
        for obj in &objects {
            match s3.delete_object(&obj.key).await {
                Ok(()) => deleted_count += 1,
                Err(err) => {
                    all_deleted = false;
                    errors.push(format!("S3 delete_object({}) failed: {err}", obj.key));
                }
            }
        }

        summary.pruned_s3_objects += deleted_count;
        if all_deleted {
            summary.pruned_s3_revisions.push(revision.clone());
            if let Err(err) = config::mark_publication_pruned(&key_str, &revision, now).await {
                errors.push(format!(
                    "mark_publication_pruned({key_str}/{revision}) failed: {err}"
                ));
            }
        }
    }
}

fn delete_order_rank(key: &str) -> u8 {
    let filename = key.rsplit('/').next().unwrap_or(key);
    if filename == "manifest.json" {
        0
    } else if filename.ends_with(".sha256") {
        1
    } else {
        2
    }
}

async fn resolve_artifact_keys(
    options: &PruneOptions<'_>,
    errors: &mut Vec<String>,
) -> Vec<ArtifactKey> {
    if let Some(explicit) = &options.artifact_keys {
        return explicit.clone();
    }
    let mut keys: Vec<ArtifactKey> = vec![
        ArtifactKey::MacosCommander,
        ArtifactKey::MacosStation,
        ArtifactKey::MacosTechnician,
        ArtifactKey::MacosChromium,
    ];
    let mut seen: BTreeSet<String> = keys.iter().map(ArtifactKey::as_str).collect();

    if let Some((key, _)) = &options.newly_published {
        let s = key.as_str();
        if seen.insert(s) {
            keys.push(key.clone());
        }
    }
    for key_str in options.extra_pins.keys() {
        if let Ok(parsed) = ArtifactKey::parse(key_str)
            && seen.insert(parsed.as_str())
        {
            keys.push(parsed);
        }
    }
    match config::list_active_artifact_keys().await {
        Ok(db_keys) => {
            for key_str in db_keys {
                if let Ok(parsed) = ArtifactKey::parse(&key_str)
                    && seen.insert(parsed.as_str())
                {
                    keys.push(parsed);
                }
            }
        }
        Err(err) => errors.push(format!("list active artifact keys: {err}")),
    }

    keys
}

/// Builds the **Protected Pin Set `P`** from live SQLite tables plus caller pins.
pub(crate) async fn collect_protected_pins(
    options: &PruneOptions<'_>,
    errors: &mut Vec<String>,
) -> ProtectedPins {
    let mut pins = ProtectedPins::default();

    // Always pin the compiled-in Chromium CEF runtime revision so active Commander signing never
    // loses its runtime dependency.
    pins.insert_scoped(
        &ArtifactKey::MacosChromium.as_str(),
        format!("{CEF_VERSION}/{CEF_PLATFORM}"),
    );

    // Newly published revision itself is always protected.
    if let Some((artifact_key, revision)) = &options.newly_published {
        pins.insert_scoped(&artifact_key.as_str(), revision.clone());
    }

    // Caller-supplied extra pins.
    for (artifact_key, revisions) in &options.extra_pins {
        for rev in revisions {
            pins.insert_scoped(artifact_key, rev.clone());
        }
    }

    // 1. Open operations (`status IN ('queued', 'running')`).
    match db::sql(
        "SELECT id, params, result
         FROM operations
         WHERE status IN ('queued', 'running')",
    ) {
        Ok(q) => match q.select().await {
            Ok(rows) => {
                for row in rows {
                    if let Ok(id_str) = row.try_get::<String>(0)
                        && let Ok(uuid) = Uuid::parse_str(&id_str)
                    {
                        pins.open_operation_ids.insert(uuid);
                    }
                    for col in [1usize, 2usize] {
                        if let Ok(Some(raw)) = row.try_get::<Option<String>>(col) {
                            extract_pins_from_text(&raw, &mut pins);
                        }
                    }
                }
            }
            Err(err) => errors.push(format!("read open operations for prune pins: {err}")),
        },
        Err(err) => errors.push(format!("prepare open operations prune query: {err}")),
    }

    // 2. Node records (`nodes.version`).
    match db::sql("SELECT version FROM nodes WHERE version IS NOT NULL") {
        Ok(q) => match q.select().await {
            Ok(rows) => {
                for row in rows {
                    if let Ok(Some(ver)) = row.try_get::<Option<String>>(0) {
                        extract_pins_from_text(&ver, &mut pins);
                    }
                }
            }
            Err(err) => errors.push(format!("read nodes for prune pins: {err}")),
        },
        Err(err) => errors.push(format!("prepare nodes prune query: {err}")),
    }

    // 3. Tool records (`tools.desired_version`, `installed_version`, `release`, `confirmed_intent`).
    match db::sql(
        "SELECT desired_version, installed_version, release, confirmed_intent
         FROM tools
         WHERE desired_version IS NOT NULL
            OR installed_version IS NOT NULL
            OR release IS NOT NULL
            OR confirmed_intent IS NOT NULL",
    ) {
        Ok(q) => match q.select().await {
            Ok(rows) => {
                for row in rows {
                    for col in 0..4 {
                        if let Ok(Some(raw)) = row.try_get::<Option<String>>(col) {
                            extract_pins_from_text(&raw, &mut pins);
                        }
                    }
                }
            }
            Err(err) => errors.push(format!("read tools for prune pins: {err}")),
        },
        Err(err) => errors.push(format!("prepare tools prune query: {err}")),
    }

    // 4. Gateway fleet rollout state (`gateway_fleet_rollout`).
    if let Ok(q) = db::sql(
        "SELECT last_rolled_out_gateway_sha, last_rolled_out_agent_sha, latest
         FROM gateway_fleet_rollout
         WHERE id = 1",
    ) && let Ok(Some(row)) = q.select_one().await
    {
        for col in 0..3 {
            if let Ok(Some(raw)) = row.try_get::<Option<String>>(col) {
                extract_pins_from_text(&raw, &mut pins);
            }
        }
    }

    // 5. Gateway releases (active or most recent verified + its rollback `previous`).
    if let Ok(q) = db::sql(
        "SELECT sha, previous
         FROM gateway_releases
         WHERE outcome IN ('queued', 'running')
            OR id = (SELECT id FROM gateway_releases WHERE outcome = 'verified' ORDER BY id DESC LIMIT 1)",
    ) && let Ok(rows) = q.select().await
    {
        for row in rows {
            for col in 0..2 {
                if let Ok(Some(raw)) = row.try_get::<Option<String>>(col) {
                    extract_pins_from_text(&raw, &mut pins);
                }
            }
        }
    }

    pins
}

/// Extracts protected commit SHAs (40-hex), archive SHA-256 digests (64-hex), and CEF
/// `<cef_version>/<platform>` pairs from JSON or raw text columns.
fn extract_pins_from_text(raw: &str, pins: &mut ProtectedPins) {
    if let Ok(value) = serde_json::from_str::<Value>(raw) {
        extract_pins_from_json(&value, pins);
    } else {
        extract_hex_tokens(raw, pins);
    }
}

fn extract_pins_from_json(value: &Value, pins: &mut ProtectedPins) {
    match value {
        Value::String(s) => {
            extract_hex_tokens(s, pins);
        }
        Value::Array(items) => {
            for item in items {
                extract_pins_from_json(item, pins);
            }
        }
        Value::Object(map) => {
            if let (Some(Value::String(cef)), Some(Value::String(plat))) =
                (map.get("cef_version"), map.get("platform"))
                && !cef.is_empty()
                && !plat.is_empty()
            {
                pins.insert_scoped(
                    &ArtifactKey::MacosChromium.as_str(),
                    format!("{cef}/{plat}"),
                );
            }
            for (k, v) in map {
                if let Value::String(s) = v {
                    if matches!(k.as_str(), "sha256" | "archive_sha256" | "binary_sha256")
                        && is_sha256_hex(s)
                    {
                        pins.archive_sha256s.insert(s.clone());
                    }
                    if matches!(
                        k.as_str(),
                        "source_commit"
                            | "commit"
                            | "sha"
                            | "gateway_sha"
                            | "agent_sha"
                            | "desired_version"
                            | "installed_version"
                            | "revision"
                    ) && is_valid_source_commit(s)
                    {
                        pins.global_revisions.insert(s.clone());
                    }
                }
                extract_pins_from_json(v, pins);
            }
        }
        _ => {}
    }
}

fn extract_hex_tokens(text: &str, pins: &mut ProtectedPins) {
    let trimmed = text.trim();
    if is_valid_source_commit(trimmed) {
        pins.global_revisions.insert(trimmed.to_owned());
        return;
    }
    if is_sha256_hex(trimmed) {
        pins.archive_sha256s.insert(trimmed.to_owned());
        return;
    }
    for token in trimmed.split(|c: char| !c.is_ascii_hexdigit()) {
        if token.len() == 40 && is_valid_source_commit(token) {
            pins.global_revisions.insert(token.to_owned());
        } else if token.len() == 64 && is_sha256_hex(token) {
            pins.archive_sha256s.insert(token.to_owned());
        }
    }
}

fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}
