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
//! All pruning errors are collected and logged without ever failing or pausing Hub/Fleet/
//! Signing/Polar automation.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use orbit_proto::macos_app_install::ApprovedMacApp;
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
    /// Per-artifact `max_releases` overrides (`artifact_key -> max_releases`) merged on top of
    /// `release_pipelines` storage overrides, falling back to the global `max_releases`.
    pub max_releases_by_artifact: BTreeMap<String, usize>,
    /// Grace window protecting recently uploaded or retained entries (defaults to 10 minutes).
    pub grace_window: Duration,
    /// Reference UTC clock (defaults to `Utc::now()`; injectable for deterministic tests).
    pub now: DateTime<Utc>,
    /// Optional live node-state store used to trace reported `NodeState.conn_server` digests back to
    /// `release_publications` rows so max-`N` S3 pruning never deletes a Linux Conn Server revision
    /// still active on any known host.
    pub node_states: Option<&'a crate::converge::NodeStates>,
}

impl Default for PruneOptions<'_> {
    fn default() -> Self {
        Self {
            local_storage_root: None,
            artifact_keys: None,
            newly_published: None,
            extra_pins: BTreeMap::new(),
            max_releases_override: None,
            max_releases_by_artifact: BTreeMap::new(),
            grace_window: DEFAULT_PRUNE_GRACE_WINDOW,
            now: Utc::now(),
            node_states: None,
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
    /// Protected [`orbit_proto::conn_server::ConnServerIdentity::digest`] values reported by live/known
    /// nodes (`NodeState.conn_server`).
    pub conn_server_digests: BTreeSet<String>,
    /// Host Conn Server release IDs (a pinned release's archive SHA-256) live/known nodes report
    /// running or reconciling against (`NodeState.conn_server_observation`).
    pub conn_server_releases: BTreeSet<String>,
    /// A possibly running standalone host has no known release to protect.
    pub conn_server_unresolved: bool,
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
/// Fails CLOSED on any database config or pin read error: records the error in
/// [`PruneReport::errors`] and aborts pruning without deleting any S3 objects or local directories,
/// while still returning a non-fatal report so automation never pauses.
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
            report.errors.push(format!(
                "load release storage config (aborting prune fail-closed): {err}"
            ));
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
    let max_releases = match (options.max_releases_override, storage_config) {
        (Some(n), _) => n.max(1),
        (None, Some(cfg)) => cfg.max_releases_per_artifact.max(1),
        (None, None) => config::configured_max_releases().await.max(1),
    };

    let mut report = PruneReport {
        s3_configured: storage_config.is_some(),
        max_releases_per_artifact: max_releases,
        ..PruneReport::default()
    };

    // Fail CLOSED if ANY protected pin query fails — never prune with an incomplete pin set `P`.
    let mut pins = match collect_protected_pins(options).await {
        Ok(pins) => pins,
        Err(pin_errors) => {
            report.errors.extend(pin_errors);
            return report;
        }
    };

    // Fail CLOSED if resolving target artifact keys from SQLite fails.
    let artifact_keys =
        match resolve_artifact_keys(options, storage_config, http, &mut report.errors).await {
            Ok(keys) => keys,
            Err(err) => {
                report.errors.push(err);
                return report;
            }
        };

    // Fail CLOSED if reading per-artifact retention overrides from `release_pipelines` fails.
    let mut max_releases_by_artifact =
        match crate::release_pipelines::max_releases_by_artifact().await {
            Ok(map) => map,
            Err(err) => {
                report.errors.push(format!(
                "load release_pipelines max_releases overrides (aborting prune fail-closed): {err}"
            ));
                return report;
            }
        };
    for (k, v) in &options.max_releases_by_artifact {
        max_releases_by_artifact.insert(k.clone(), (*v).max(1));
    }

    // Map of `artifact_key -> Keep Set K` built from `P ∪ Top-N(release_publications)`.
    let mut keep_sets_by_artifact: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut failed_artifact_keys: BTreeSet<String> = BTreeSet::new();

    for key in &artifact_keys {
        let key_str = key.as_str();
        let artifact_max_releases = max_releases_by_artifact
            .get(&key_str)
            .copied()
            .unwrap_or(max_releases)
            .max(1);
        let active_rows = match config::list_active_publications(&key_str).await {
            Ok(rows) => rows,
            Err(err) => {
                // Fail CLOSED for this artifact key: record error and skip ALL S3 and local
                // pruning for it rather than falling back to an empty publication list.
                report.errors.push(format!(
                    "list active publications for {key_str} (skipping prune fail-closed): {err}"
                ));
                failed_artifact_keys.insert(key_str);
                continue;
            }
        };

        // Any active publication whose archive_sha256 or Linux Conn Server identity digest is
        // referenced by a node/tool enters P.
        for row in &active_rows {
            if pins.archive_sha256s.contains(&row.archive_sha256)
                || (key.holds_linux_conn_server()
                    && (pins.conn_server_releases.contains(&row.archive_sha256)
                        || pins.conn_server_releases.contains(&row.revision)
                        || pins.conn_server_releases.iter().any(|id| {
                            id.split_once("-station-").is_some_and(|(_, sha)| {
                                sha.len() >= 12 && row.revision.starts_with(sha)
                            })
                        })
                        || row
                            .conn_server_identity()
                            .is_some_and(|id| pins.conn_server_digests.contains(&id.digest()))))
            {
                pins.insert_scoped(&key_str, row.revision.clone());
            }
        }

        let pinned_for_key = pins.revisions_for(&key_str);
        let mut keep_set = pinned_for_key.clone();

        // Top-N verified unpruned rows in `release_publications` ordered by `(published_at DESC, id DESC)`.
        for row in active_rows.iter().take(artifact_max_releases) {
            keep_set.insert(row.revision.clone());
        }

        let mut summary = ArtifactPruneSummary {
            artifact_key: key_str.clone(),
            max_releases: artifact_max_releases,
            pinned_revisions: pinned_for_key.into_iter().collect(),
            kept_revisions: keep_set.iter().cloned().collect(),
            ..ArtifactPruneSummary::default()
        };

        if let (Some(cfg), Some(client)) = (storage_config, http) {
            if key.holds_linux_conn_server()
                && (options.node_states.is_none() || pins.conn_server_unresolved)
            {
                tracing::warn!(
                    artifact_key = %key_str,
                    "skipping S3 deletion of Linux Conn Server releases because host release protection is incomplete"
                );
            } else {
                let s3 = cfg.s3(client);
                prune_s3_artifact(
                    &s3,
                    key,
                    &mut keep_set,
                    &active_rows,
                    artifact_max_releases,
                    options.grace_window,
                    options.now,
                    &mut summary,
                    &mut report.errors,
                )
                .await;
            }
        }

        keep_sets_by_artifact.insert(key_str, keep_set);
        report.artifacts.push(summary);
    }

    // Always prune Hub local retained signing directories when `local_storage_root` is provided,
    // even if S3 storage is not yet configured — strictly scoped to `options.artifact_keys` (when
    // specified) and excluding any artifact key whose ledger query failed.
    if let Some(local_root) = options.local_storage_root {
        // A retained directory belongs to both keys of a renamed product, so a ledger that failed for
        // one of them blocks the other as well.
        for keys in [
            ArtifactKey::macos_conn_keys(),
            ArtifactKey::macos_conn_server_keys(),
            ArtifactKey::macos_agent_keys(),
        ] {
            let keys = keys.map(|key| key.as_str());
            if keys.iter().any(|key| failed_artifact_keys.contains(key)) {
                failed_artifact_keys.extend(keys);
            }
        }
        let allowed_artifact_keys: Option<BTreeSet<String>> = match &options.artifact_keys {
            Some(requested) => Some(
                requested
                    .iter()
                    .map(ArtifactKey::as_str)
                    .filter(|k| !failed_artifact_keys.contains(k))
                    .collect(),
            ),
            None if !failed_artifact_keys.is_empty() => Some(
                artifact_keys
                    .iter()
                    .map(ArtifactKey::as_str)
                    .filter(|k| !failed_artifact_keys.contains(k))
                    .collect(),
            ),
            None => None,
        };

        if allowed_artifact_keys
            .as_ref()
            .is_none_or(|set| !set.is_empty())
        {
            let policy = LocalPrunePolicy {
                max_releases_per_artifact: max_releases,
                grace_window: options.grace_window,
                now: options.now,
                protected_global_revisions: pins.global_revisions,
                protected_scoped_revisions: pins.scoped_revisions,
                protected_sha256s: pins.archive_sha256s,
                protected_operation_ids: pins.open_operation_ids,
                keep_revisions_by_artifact: keep_sets_by_artifact,
                allowed_artifact_keys,
            };
            let local_root_buf = local_root.to_path_buf();
            match tokio::task::spawn_blocking(move || prune_retained(&local_root_buf, &policy))
                .await
            {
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
    }

    report
}

fn apply_local_report(report: &mut PruneReport, local: LocalPruneReport) {
    report.pruned_local_dirs = local.pruned_operation_ids;
    report.kept_local_dirs = local.kept_dirs;
    report.skipped_local_grace_dirs = local.skipped_grace_dirs;
    report.errors.extend(local.errors);
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper threads S3 client, keep set, ledger rows, max_releases, grace window, and output accumulators"
)]
async fn prune_s3_artifact(
    s3: &S3Client<'_>,
    artifact_key: &ArtifactKey,
    keep_set: &mut BTreeSet<String>,
    active_rows: &[config::PublicationRecord],
    max_releases: usize,
    grace_window: Duration,
    now: DateTime<Utc>,
    summary: &mut ArtifactPruneSummary,
    errors: &mut Vec<String>,
) {
    let key_str = artifact_key.as_str();
    let list_prefix = format!("{key_str}/");
    // Hub backups share the bucket and keep their own `latest` / `previous` rotation.
    if crate::hub_backup::is_hub_backup_key(&list_prefix) {
        errors.push(format!(
            "refusing to prune {list_prefix}: reserved for Hub backups"
        ));
        return;
    }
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
        if crate::hub_backup::is_hub_backup_key(&obj.key) {
            continue;
        }
        if let Some(revision) = artifact_key.revision_from_object_key(&obj.key) {
            by_revision.entry(revision).or_default().push(obj);
        }
    }

    // Protect pre-existing S3 objects not yet tracked in `release_publications` (e.g., a fresh or
    // restored Hub pointing at an existing `orbit-releases` bucket): when SQLite holds fewer
    // than `max_releases` active rows, union the top `max_releases` newest S3 revisions (ordered
    // by newest object `last_modified` DESC) into `keep_set`.
    if active_rows.len() < max_releases && !by_revision.is_empty() {
        let mut s3_ranked: Vec<(Option<DateTime<Utc>>, &String)> = by_revision
            .iter()
            .map(|(rev, objs)| {
                let newest = objs
                    .iter()
                    .filter_map(|o| o.last_modified)
                    .chain(ledger_published_at.get(rev.as_str()).copied())
                    .max();
                (newest, rev)
            })
            .collect();
        s3_ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(a.1)));
        for (_, rev) in s3_ranked.into_iter().take(max_releases) {
            keep_set.insert(rev.clone());
        }
        summary.kept_revisions = keep_set.iter().cloned().collect();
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
    storage_config: Option<&ReleaseStorageConfig>,
    http: Option<&reqwest::Client>,
    errors: &mut Vec<String>,
) -> Result<Vec<ArtifactKey>, String> {
    if let Some(explicit) = &options.artifact_keys {
        return Ok(explicit.clone());
    }
    let mut keys: Vec<ArtifactKey> = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();

    let db_keys = config::list_active_artifact_keys()
        .await
        .map_err(|err| format!("list active artifact keys (aborting prune fail-closed): {err}"))?;
    for key_str in db_keys {
        if let Ok(parsed) = ArtifactKey::parse(&key_str)
            && seen.insert(parsed.as_str())
        {
            keys.push(parsed);
        }
    }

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

    // Also discover any orphaned S3 release prefixes strictly inside the release namespaces
    // (`macos/`, `linux/`, `static/`) — never listing the bucket root and never touching
    // `hub-backups/`.
    if let (Some(cfg), Some(client)) = (storage_config, http) {
        let s3 = cfg.s3(client);
        for namespace in ["macos/", "linux/", "static/"] {
            match s3.list_objects_v2(namespace).await {
                Ok(objects) => {
                    for obj in objects {
                        let mut parts = obj.key.split('/');
                        if let (Some(ns), Some(slug)) = (parts.next(), parts.next()) {
                            let candidate = format!("{ns}/{slug}");
                            if let Ok(parsed) = ArtifactKey::parse(&candidate)
                                && seen.insert(parsed.as_str())
                            {
                                keys.push(parsed);
                            }
                        }
                    }
                }
                Err(err) => {
                    errors.push(format!("list S3 namespace {namespace}: {err}"));
                }
            }
        }
    }

    Ok(keys)
}

/// Builds the **Protected Pin Set `P`** from live SQLite tables plus caller pins.
///
/// Fails CLOSED (`Err(errors)`) if ANY pin query fails so pruning never proceeds with an
/// incomplete pin set.
pub(crate) async fn collect_protected_pins(
    options: &PruneOptions<'_>,
) -> Result<ProtectedPins, Vec<String>> {
    let mut pins = ProtectedPins::default();
    let mut errors = Vec::new();

    // Always pin the compiled-in Chromium CEF runtime revision so active Conn signing never
    // loses its runtime dependency.
    pins.insert_scoped(
        &ArtifactKey::macos_chromium().as_str(),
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

    // Node-reported Conn Server digests (`NodeState.conn_server`) and the host releases nodes actually run
    // (`NodeState.conn_server_observation`), traced back to `linux/conn-server` and `linux/station`
    // publications during pruning so no revision active on any known host is ever deleted.
    if let Some(node_states) = options.node_states {
        pins.conn_server_digests
            .extend(node_states.reported_conn_server_digests());
        let (releases, unresolved) = node_states.conn_server_retention();
        pins.conn_server_releases.extend(releases);
        pins.conn_server_unresolved = unresolved;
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

    // 3. Tool records (`tools.desired_version`, `installed_version`, `release`, `confirmed_intent`),
    //    excluding non-core Orbit apps which are scoped per artifact key in step 6b below.
    match db::sql(
        "SELECT desired_version, installed_version, release, confirmed_intent
         FROM tools
         WHERE NOT (manager = 'orbit' AND package != 'orbit-agent')
           AND (desired_version IS NOT NULL
             OR installed_version IS NOT NULL
             OR release IS NOT NULL
             OR confirmed_intent IS NOT NULL)",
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

    // 4. Hub fleet rollout state (`hub_fleet_rollout`).
    match db::sql(
        "SELECT last_rolled_out_hub_sha, last_rolled_out_agent_sha, latest
         FROM hub_fleet_rollout
         WHERE id = 1",
    ) {
        Ok(q) => match q.select_one().await {
            Ok(Some(row)) => {
                for col in 0..3 {
                    if let Ok(Some(raw)) = row.try_get::<Option<String>>(col) {
                        extract_pins_from_text(&raw, &mut pins);
                    }
                }
            }
            Ok(None) => {}
            Err(err) => errors.push(format!("read hub_fleet_rollout for prune pins: {err}")),
        },
        Err(err) => errors.push(format!("prepare hub_fleet_rollout prune query: {err}")),
    }

    // 5. Hub releases (active or most recent verified + its rollback `previous`).
    match db::sql(
        "SELECT sha, previous
         FROM hub_releases
         WHERE outcome IN ('queued', 'running')
            OR id = (SELECT id FROM hub_releases WHERE outcome = 'verified' ORDER BY id DESC LIMIT 1)",
    ) {
        Ok(q) => match q.select().await {
            Ok(rows) => {
                for row in rows {
                    for col in 0..2 {
                        if let Ok(Some(raw)) = row.try_get::<Option<String>>(col) {
                            extract_pins_from_text(&raw, &mut pins);
                        }
                    }
                }
            }
            Err(err) => errors.push(format!("read hub_releases for prune pins: {err}")),
        },
        Err(err) => errors.push(format!("prepare hub_releases prune query: {err}")),
    }

    // 6. Unified Orbit-delivered app Tool records (`manager = 'orbit' AND package != 'orbit-agent'`).
    // Protect every revision currently installed, in-flight, or rollback-eligible (`desired_version`,
    // `installed_version`, `previous_version`) on any enrolled node.
    // Collect ALL configured `storage.artifact_key` values per `delivery.target_id`, pipeline `id`,
    // and `effective_package()` (plus any built-in fallback key) so multiple pipelines sharing a
    // target/package never overwrite each other's protection pins. The delivery target, not the package
    // an install is recorded under, decides whether a renamed built-in app's second key counts.
    let pipeline_delivery_keys: BTreeMap<String, BTreeSet<ArtifactKey>> =
        match crate::release_pipelines::list_release_pipelines().await {
            Ok(records) => {
                let mut map: BTreeMap<String, BTreeSet<ArtifactKey>> = BTreeMap::new();
                for record in records {
                    let effective_pkg = record.pipeline.effective_package().to_owned();
                    let pipeline_id = record.pipeline.id.as_str().to_owned();
                    let delivery_target = record
                        .pipeline
                        .delivery
                        .as_ref()
                        .map(|d| d.target_id.as_str().to_owned());
                    if let Some(storage) = record.pipeline.storage
                        && let Ok(key) = storage.parsed_artifact_key()
                    {
                        let target_id = delivery_target.unwrap_or_else(|| pipeline_id.clone());
                        let keys = key.delivery_keys(ApprovedMacApp::from_slug(&target_id));
                        for name in [target_id, effective_pkg, pipeline_id] {
                            map.entry(name).or_default().extend(keys.iter().cloned());
                        }
                    }
                }
                map
            }
            Err(err) => {
                errors.push(format!(
                    "read release_pipelines for delivery pin mapping: {err}"
                ));
                BTreeMap::new()
            }
        };
    match db::sql(
        "SELECT package, desired_version, installed_version, previous_version
         FROM tools
         WHERE manager = 'orbit' AND package != 'orbit-agent'",
    ) {
        Ok(q) => match q.select().await {
            Ok(rows) => {
                for row in rows {
                    let package = match row.try_get::<String>(0) {
                        Ok(pkg) => pkg,
                        Err(err) => {
                            errors.push(format!("read tools.package for prune pins: {err}"));
                            continue;
                        }
                    };
                    let scoped_keys: Vec<String> =
                        delivery_app_id_artifact_keys(&package, &pipeline_delivery_keys)
                            .into_iter()
                            .map(|k| k.as_str())
                            .collect();
                    for col in 1..=3 {
                        match row.try_get::<Option<String>>(col) {
                            Ok(Some(rev)) if is_valid_source_commit(&rev) => {
                                if scoped_keys.is_empty() {
                                    pins.global_revisions.insert(rev);
                                } else {
                                    for artifact_key in &scoped_keys {
                                        pins.insert_scoped(artifact_key, rev.clone());
                                    }
                                }
                            }
                            Ok(_) => {}
                            Err(err) => errors.push(format!(
                                "read orbit app tools column {col} for prune pins: {err}"
                            )),
                        }
                    }
                }
            }
            Err(err) => errors.push(format!("read orbit app tools for prune pins: {err}")),
        },
        Err(err) => errors.push(format!("prepare orbit app tools prune query: {err}")),
    }

    // 7. The newest active Linux Conn Server publication under each of its keys.
    for key in ArtifactKey::linux_conn_server_keys() {
        let key = key.as_str();
        match config::latest_active_publication(&key).await {
            Ok(Some(active)) => pins.insert_scoped(&key, active.revision),
            Ok(None) => {}
            Err(err) => errors.push(format!(
                "read active {key} publication for prune pins: {err}"
            )),
        }
    }

    if !errors.is_empty() {
        return Err(errors);
    }

    Ok(pins)
}

fn delivery_app_id_artifact_keys(
    app_id: &str,
    pipeline_delivery_keys: &BTreeMap<String, BTreeSet<ArtifactKey>>,
) -> BTreeSet<ArtifactKey> {
    let mut keys = pipeline_delivery_keys
        .get(app_id)
        .cloned()
        .unwrap_or_default();
    match app_id {
        "commander" | "conn" => keys.extend(ArtifactKey::macos_conn_keys()),
        "station" | "conn-server" => keys.extend(ArtifactKey::macos_conn_server_keys()),
        "technician" | "agent" => keys.extend(ArtifactKey::macos_agent_keys()),
        other => keys.extend(ArtifactKey::macos(other).ok()),
    }
    keys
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
                    &ArtifactKey::macos_chromium().as_str(),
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
