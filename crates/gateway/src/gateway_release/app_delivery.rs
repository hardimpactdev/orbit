//! Hub-internal automatic macOS `.app` bundle delivery over UpCloud S3 + `macos.app_install`.
//!
//! Strictly error-isolated from Gateway releases, fleet rollouts, signing, and Polar automation:
//! - Runs only when UpCloud S3 `release_artifact_storage` is configured and an active
//!   `release_publications` row exists for an approved macOS app.
//! - Under an active promotion, delivers the macOS Station only as the Hub-retained Mini-signed output
//!   of the promoted `station-darwin-arm64` build: the publication at the entry's own `built_at`,
//!   linked to the succeeded retained Agent Station signing run on `mini` that signed exactly the
//!   entry's unsigned input. An unsigned, unlinked or mismatched publication, or an unrelated newer
//!   one, is never delivered in its place. Commander, Orbit and Remote Control use the latest
//!   publication. Only Macs opted into Remote Control receive it.
//! - Discovers eligible online enrolled macOS nodes running a managed post-baseline Technician.
//! - Reuses `fleet::macos_node_busy` so an active signing run, Polar release, CI Scale Set job,
//!   or agent update is never interrupted (records `deferred_busy` without burning attempts).
//! - Skips already-converged nodes (`installed_revision == latest.revision`), backs off after 3
//!   consecutive failures for 15 minutes (resetting immediately when a newer revision publishes),
//!   and enforces single-flight concurrency safety via per-`(node, app)` locks, atomic DB `running`
//!   claims, and deterministic `Idempotency-Key` receipts.
//! - Mints a short-lived 15-minute (900s) SigV4 presigned GET URL strictly in memory right before
//!   sealing `AppInstallOrder` to the target node's X25519 key (never persisted to SQLite or
//!   logged unredacted), and redacts all URL query strings/credentials before storing `last_error`.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use orbit_gateway_core::{
    db::{
        self, Status,
        activities::{self, NewActivity},
        idempotency::{self as idb, NewRecord},
        tools,
    },
    locks::{Key, ResourceKind},
    macos_signing,
    operations::{self, JobError},
    release_pipelines::{self, NodeSelector, PipelineKind},
    release_storage::{
        ArtifactKey, DEFAULT_PRESIGN_TTL_SECS, PruneOptions, PublicationRecord, ReleaseManifest,
        ReleaseStorageConfig, config as storage_config, http_client, run_prune_with_config,
    },
};
use orbit_proto::{
    action,
    macos_app_install::{
        AppInstallOrder, AppInstallReceipt, AppInstallTarget, ApprovedMacApp, MacAppInstallScope,
        is_valid_public_download_host, is_valid_release_version, redact_download_url,
    },
    macos_signing::{
        MACOS_APP_INSTALL_CAPABILITY, MACOS_APP_INSTALL_DRIFT_SCAN_CAPABILITY,
        MACOS_APP_INSTALL_TEAM_ANCHOR_CAPABILITY, SignedCefRuntimeBinding,
        is_valid_bundle_identifier, is_valid_source_commit,
    },
};
use serde_json::{Value, json};
use tokio::sync::Notify;
use uuid::Uuid;

use crate::AppState;

use super::{
    automation::{
        self,
        fleet::{self, NodeLockCheck},
        promoted,
    },
    macos_signing::auto::TRUSTED_BASELINE_SIGNER_COMMIT,
};

/// Short-lived SigV4 presigned GET URL TTL (15 minutes).
pub(crate) const PRESIGN_TTL_SECS: u64 = DEFAULT_PRESIGN_TTL_SECS;

/// Consecutive failed attempts for the same `desired_revision` before backoff kicks in.
pub(crate) const MAX_IMMEDIATE_ATTEMPTS: u32 = 3;

/// Backoff window after [`MAX_IMMEDIATE_ATTEMPTS`] failures for the same `desired_revision` (15m).
pub(crate) const FAILURE_BACKOFF: Duration = Duration::from_secs(15 * 60);

/// Minimum coalescing cooldown between consecutive automatic upgrades of the same `(node, app)` (15m).
///
/// First-ever installs (`installed_at.is_none()`) bypass this window immediately. Upgrades arriving
/// within this window defer without burning retry attempts and coalesce onto the latest published
/// revision once the window expires.
pub(crate) const APP_DELIVERY_COOLDOWN: Duration = Duration::from_secs(15 * 60);

/// Maximum byte length stored in redacted delivery error messages.
const MAX_STORED_ERROR_BYTES: usize = 1024;

/// Maximum byte length read when falling back to S3 `manifest.json` metadata.
const MAX_MANIFEST_BYTES: usize = 64 * 1024;

/// Internal Hub caller identity for `operation_idempotency_keys` (matching `fleet.rs`).
const IDEMPOTENCY_CALLER: &str = "gateway";

/// Audit command recorded in `activities` for automatic macOS app deliveries.
const AUDIT_COMMAND: &str = "gateway:auto-app-delivery:reconcile";

/// Audit path recorded alongside [`AUDIT_COMMAND`].
const AUDIT_PATH: &str = "/api/v1/gateway/release-automation";

/// Approved macOS `.app` bundles reconciled automatically from UpCloud S3 onto enrolled Macs.
const MANAGED_APPS: &[ApprovedMacApp] = ApprovedMacApp::ALL;

/// Error code settled when an agent returns a malformed or mismatched `AppInstallReceipt`.
const ERROR_BAD_RECEIPT: &str = "macos_app_install.bad_receipt";

/// Error code settled when presigning the S3 archive download URL fails before dispatch.
const ERROR_PRESIGN_FAILED: &str = "macos_app_install.presign_failed";

fn builtin_display_name(app: ApprovedMacApp) -> &'static str {
    match app {
        ApprovedMacApp::Commander => "Commander",
        ApprovedMacApp::Station => "Agent Station",
        ApprovedMacApp::Orbit => "Orbit",
        ApprovedMacApp::RemoteControl => "Orbit Remote Control",
    }
}

fn artifact_key_for(app: ApprovedMacApp) -> ArtifactKey {
    match app {
        ApprovedMacApp::Commander => ArtifactKey::macos_commander(),
        ApprovedMacApp::Station => ArtifactKey::macos_station(),
        ApprovedMacApp::Orbit => ArtifactKey::macos_orbit(),
        ApprovedMacApp::RemoteControl => ArtifactKey::macos_remote_control(),
    }
}

const fn signing_bundle_wire_for(app: ApprovedMacApp) -> &'static str {
    match app {
        ApprovedMacApp::Commander => "conn_gpui",
        ApprovedMacApp::Station => "station",
        ApprovedMacApp::Orbit => "orbit",
        ApprovedMacApp::RemoteControl => "remote_control",
    }
}

/// Single-flight coalescer ensuring at most one background reconcile loop runs at a time,
/// concurrent wakes never get dropped at loop exit, and `deferred_busy` / cooldown waits wake
/// immediately when a fresh trigger or forced flush arrives.
struct SingleFlightCoalescer {
    in_flight: AtomicBool,
    rerun: AtomicBool,
    force: AtomicBool,
    notify: Notify,
}

impl SingleFlightCoalescer {
    const fn new() -> Self {
        Self {
            in_flight: AtomicBool::new(false),
            rerun: AtomicBool::new(false),
            force: AtomicBool::new(false),
            notify: Notify::const_new(),
        }
    }

    /// Tries to claim the sole in-flight worker slot for a normal (non-forced) pass.
    #[cfg(test)]
    fn try_enter(&self) -> bool {
        self.try_enter_with_force(false)
    }

    /// Tries to claim the sole in-flight worker slot.
    ///
    /// When `force` is `true`, marks the next pass as forced (bypassing cooldown) before waking
    /// any parked worker or attempting to claim the slot.
    ///
    /// If another worker is already running, marks `rerun`, wakes any `deferred_busy` or cooldown
    /// wait immediately, and re-checks the slot to close the exit race without losing a wake.
    fn try_enter_with_force(&self, force: bool) -> bool {
        if force {
            self.force.store(true, Ordering::Release);
        }
        if self
            .in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            return true;
        }
        self.rerun.store(true, Ordering::Release);
        self.notify.notify_one();
        self.in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// Clears `rerun` and consumes any pending `force` flag for the pass about to begin.
    fn begin_pass(&self) -> bool {
        self.rerun.store(false, Ordering::Release);
        self.force.swap(false, Ordering::AcqRel)
    }

    fn request_rerun(&self) {
        self.rerun.store(true, Ordering::Release);
    }

    fn rerun_requested(&self) -> bool {
        self.rerun.load(Ordering::Acquire)
    }

    fn notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.notify.notified()
    }

    /// Either claims another loop iteration (keeping `in_flight == true`) or atomically releases
    /// `in_flight` without dropping a concurrent `try_enter` wake.
    fn should_continue_or_release(&self) -> bool {
        if self.rerun.swap(false, Ordering::AcqRel) {
            return true;
        }
        self.in_flight.store(false, Ordering::Release);
        self.rerun.load(Ordering::Acquire)
            && self
                .in_flight
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
    }
}

/// Process-wide single-flight coalescing state for [`spawn_reconcile`].
static RECONCILE_COALESCER: SingleFlightCoalescer = SingleFlightCoalescer::new();

#[derive(Debug, Clone)]
struct ManagedAppSpec {
    target_id: String,
    package_name: String,
    display_name: Option<String>,
    builtin: Option<ApprovedMacApp>,
    artifact_key: ArtifactKey,
    signing_bundle_wire: String,
    signing_node_selector: NodeSelector,
    scope: MacAppInstallScope,
    node_selector: NodeSelector,
    has_delivery_config: bool,
    restart_if_running: bool,
}

impl ManagedAppSpec {
    fn from_builtin(app: ApprovedMacApp) -> Self {
        Self {
            target_id: app.slug().to_owned(),
            package_name: app.slug().to_owned(),
            display_name: Some(builtin_display_name(app).to_owned()),
            builtin: Some(app),
            artifact_key: artifact_key_for(app),
            signing_bundle_wire: signing_bundle_wire_for(app).to_owned(),
            signing_node_selector: NodeSelector::default(),
            scope: MacAppInstallScope::Applications,
            node_selector: NodeSelector::default(),
            has_delivery_config: true,
            restart_if_running: app == ApprovedMacApp::Station,
        }
    }

    fn is_remote_control(&self) -> bool {
        self.builtin == Some(ApprovedMacApp::RemoteControl)
            || self.artifact_key == ArtifactKey::macos_remote_control()
    }

    fn is_station(&self) -> bool {
        self.builtin == Some(ApprovedMacApp::Station)
    }

    fn allows_cef_runtime(&self) -> bool {
        self.builtin.is_some_and(ApprovedMacApp::allows_cef_runtime)
    }
}

async fn load_managed_apps(errors: &mut Vec<String>) -> Vec<ManagedAppSpec> {
    let mut specs: Vec<ManagedAppSpec> = MANAGED_APPS
        .iter()
        .copied()
        .map(ManagedAppSpec::from_builtin)
        .collect();

    let records = match release_pipelines::list_enabled_release_pipelines().await {
        Ok(records) => records,
        Err(err) => {
            errors.push(format!(
                "load release_pipelines for macOS app auto-delivery: {err}"
            ));
            return specs;
        }
    };

    for record in records {
        let pipeline = record.pipeline;
        if pipeline.kind != PipelineKind::MacosApp {
            continue;
        }
        let package_name = pipeline.effective_package().to_owned();
        let (target_id, scope, node_selector, restart_if_running, has_delivery_config) =
            match pipeline.delivery {
                Some(delivery) => {
                    let target_id = delivery.target_id.as_str().to_owned();
                    if !delivery.enabled {
                        // Allow a config row with the same target_id to disable a built-in app's delivery.
                        specs.retain(|spec| {
                            spec.target_id != target_id && spec.package_name != package_name
                        });
                        continue;
                    }
                    (
                        target_id,
                        delivery.scope,
                        delivery.node_selector,
                        delivery.restart_if_running,
                        true,
                    )
                }
                None => (
                    pipeline.id.as_str().to_owned(),
                    MacAppInstallScope::Applications,
                    NodeSelector::default(),
                    false,
                    false,
                ),
            };
        let Some(storage) = pipeline.storage else {
            continue;
        };
        let Ok(artifact_key) = storage.parsed_artifact_key() else {
            continue;
        };
        let builtin = ApprovedMacApp::from_slug(&target_id);
        let display_name = pipeline
            .display_name
            .or_else(|| builtin.map(|b| builtin_display_name(b).to_owned()));
        let signing_node_selector = pipeline
            .signing
            .as_ref()
            .map(|s| s.node_selector.clone())
            .unwrap_or_default();
        let signing_bundle_wire = pipeline
            .signing
            .as_ref()
            .map(|s| s.target_id.as_str().to_owned())
            .or_else(|| builtin.map(|b| signing_bundle_wire_for(b).to_owned()))
            .unwrap_or_else(|| target_id.clone());
        let configured = ManagedAppSpec {
            target_id: target_id.clone(),
            package_name: package_name.clone(),
            display_name,
            builtin,
            artifact_key,
            signing_bundle_wire,
            signing_node_selector,
            scope,
            node_selector,
            has_delivery_config,
            restart_if_running,
        };
        if let Some(existing) = specs
            .iter_mut()
            .find(|s| s.target_id == target_id || s.package_name == package_name)
        {
            *existing = configured;
        } else {
            specs.push(configured);
        }
    }

    specs
}

fn idempotency_key_for_id(app_id: &str, node_name: &str, commit: &str) -> String {
    format!("auto:app-install:{app_id}:{node_name}:{commit}")
}

/// Deterministic Hub idempotency key for one `(app, node, commit)` delivery.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "typed wrapper retained for existing built-in tests"
    )
)]
#[must_use]
pub(crate) fn idempotency_key(app: ApprovedMacApp, node_name: &str, commit: &str) -> String {
    idempotency_key_for_id(app.slug(), node_name, commit)
}

/// Exclusive in-process lock key for one `(node, app)` delivery pass.
#[must_use]
fn delivery_lock_key(node_name: &str, app_id: &str) -> Key {
    Key::new(
        ResourceKind::Extension("macos-app-delivery"),
        format!("{node_name}:{app_id}"),
    )
}

/// Per-app reconciliation summary inside [`ReconcileReport`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct AppReconcileReport {
    pub target_revision: Option<String>,
    pub installed: Vec<String>,
    pub deferred_busy: Vec<String>,
    pub cooldown_deferred: Vec<String>,
    pub next_cooldown_wake: Option<Duration>,
    pub failed: Vec<(String, String)>,
    pub skipped_up_to_date: Vec<String>,
    pub skipped_pinned: Vec<String>,
    pub skipped_backoff: Vec<String>,
    pub skipped_in_flight: Vec<String>,
    /// Station nodes skipped because a `mac_install_failed` pause is set.
    pub skipped_paused: Vec<String>,
    pub errors: Vec<String>,
}

impl AppReconcileReport {
    fn record_cooldown_wake(&mut self, remaining: Duration) {
        self.next_cooldown_wake = Some(match self.next_cooldown_wake {
            Some(existing) => existing.min(remaining),
            None => remaining,
        });
    }
}

/// Summary of one `app_delivery::reconcile` pass (used for diagnostics and tests).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ReconcileReport {
    pub s3_configured: bool,
    pub target_revision: Option<String>,
    pub installed: Vec<String>,
    pub deferred_busy: Vec<String>,
    pub cooldown_deferred: Vec<String>,
    pub next_cooldown_wake: Option<Duration>,
    pub failed: Vec<(String, String)>,
    pub skipped_up_to_date: Vec<String>,
    pub skipped_pinned: Vec<String>,
    pub skipped_backoff: Vec<String>,
    pub skipped_in_flight: Vec<String>,
    pub skipped_paused: Vec<String>,
    pub errors: Vec<String>,
    pub apps: BTreeMap<ApprovedMacApp, AppReconcileReport>,
    pub pipelines: BTreeMap<String, AppReconcileReport>,
}

impl ReconcileReport {
    fn merge_spec(&mut self, spec: &ManagedAppSpec, app_report: AppReconcileReport) {
        if self.target_revision.is_none() {
            self.target_revision = app_report.target_revision.clone();
        }
        self.installed.extend(app_report.installed.iter().cloned());
        self.deferred_busy
            .extend(app_report.deferred_busy.iter().cloned());
        self.cooldown_deferred
            .extend(app_report.cooldown_deferred.iter().cloned());
        if let Some(wake) = app_report.next_cooldown_wake {
            self.next_cooldown_wake = Some(match self.next_cooldown_wake {
                Some(existing) => existing.min(wake),
                None => wake,
            });
        }
        self.failed.extend(app_report.failed.iter().cloned());
        self.skipped_up_to_date
            .extend(app_report.skipped_up_to_date.iter().cloned());
        self.skipped_pinned
            .extend(app_report.skipped_pinned.iter().cloned());
        self.skipped_backoff
            .extend(app_report.skipped_backoff.iter().cloned());
        self.skipped_in_flight
            .extend(app_report.skipped_in_flight.iter().cloned());
        self.skipped_paused
            .extend(app_report.skipped_paused.iter().cloned());
        self.errors.extend(app_report.errors.iter().cloned());
        if let Some(builtin) = spec.builtin {
            self.apps.insert(builtin, app_report.clone());
        }
        self.pipelines.insert(spec.target_id.clone(), app_report);
    }
}

/// Internal tuning options for deterministic testing and explicit flush overrides.
#[derive(Debug, Clone)]
pub(crate) struct ReconcileOptions<'a> {
    /// Fixed UTC clock for deterministic tests; `None` samples `Utc::now()` fresh at every step.
    pub now: Option<DateTime<Utc>>,
    pub local_storage_root: Option<&'a Path>,
    /// When `true`, runs best-effort `release_storage::run_prune_with_config` after any delivery
    /// shifts `installed_revision` / `previous_revision` pins.
    pub prune_on_shift: bool,
    /// When `true`, allows fetching S3 `manifest.json` if `release_version` is absent from local
    /// SQLite signing operations.
    pub fetch_manifest_fallback: bool,
    /// Minimum coalescing cooldown between consecutive upgrades of the same `(node, app)`.
    /// Defaults to [`APP_DELIVERY_COOLDOWN`] (15m). Ignored for first-ever installs.
    pub cooldown: Duration,
    /// When `true`, bypasses [`Self::cooldown`] immediately (e.g. urgent manual hotfix flush).
    pub force: bool,
}

impl ReconcileOptions<'_> {
    /// Returns the injected test clock if set, otherwise samples `Utc::now()` fresh.
    #[must_use]
    pub(crate) fn current_time(&self) -> DateTime<Utc> {
        self.now.unwrap_or_else(Utc::now)
    }
}

impl Default for ReconcileOptions<'_> {
    fn default() -> Self {
        Self {
            now: None,
            local_storage_root: None,
            prune_on_shift: true,
            fetch_manifest_fallback: true,
            cooldown: APP_DELIVERY_COOLDOWN,
            force: false,
        }
    }
}

/// Spawns an error-isolated, single-flight background macOS app delivery reconcile pass so
/// `automation.rs` is never blocked by long downloads or agent installs.
///
/// Concurrent wakes coalesce into at most one follow-up pass without losing wakes at exit. If any
/// node was deferred due to `macos_node_busy` or the 15-minute coalescing cooldown, waits (with no
/// locks held) for either a lock release, cooldown expiry, or an immediate fresh-trigger / forced
/// rerun notification.
pub(crate) fn spawn_reconcile(gateway: AppState, local_storage_root: Option<PathBuf>) {
    spawn_reconcile_with_force(gateway, local_storage_root, false);
}

/// Spawns (or wakes) the single-flight background macOS app delivery loop with an explicit
/// `force` flag so manual flush helpers can bypass the 15-minute coalescing cooldown immediately.
pub(crate) fn spawn_reconcile_with_force(
    gateway: AppState,
    local_storage_root: Option<PathBuf>,
    force: bool,
) {
    if !RECONCILE_COALESCER.try_enter_with_force(force) {
        return;
    }

    laravel::task::spawn(async move {
        struct PanicGuard {
            armed: bool,
        }
        impl Drop for PanicGuard {
            fn drop(&mut self) {
                if self.armed {
                    RECONCILE_COALESCER
                        .in_flight
                        .store(false, Ordering::Release);
                }
            }
        }
        let mut guard = PanicGuard { armed: true };

        loop {
            let force_pass = RECONCILE_COALESCER.begin_pass();
            let report = reconcile_with_options(
                &gateway,
                &ReconcileOptions {
                    local_storage_root: local_storage_root.as_deref(),
                    force: force_pass,
                    ..ReconcileOptions::default()
                },
            )
            .await;

            let has_busy = !report.deferred_busy.is_empty();
            let cooldown_wake = report.next_cooldown_wake;

            if has_busy || cooldown_wake.is_some() {
                let rerun_notified = RECONCILE_COALESCER.notified();
                tokio::pin!(rerun_notified);
                rerun_notified.as_mut().enable();
                if !RECONCILE_COALESCER.rerun_requested() {
                    match (has_busy, cooldown_wake) {
                        (true, Some(remaining)) => {
                            let mut releases =
                                gateway.locks.releases(Some(Duration::from_secs(60)));
                            tokio::select! {
                                () = tokio::time::sleep(remaining) => {
                                    RECONCILE_COALESCER.request_rerun();
                                }
                                _ = releases.next() => {
                                    super::automation::wake().await;
                                    RECONCILE_COALESCER.request_rerun();
                                }
                                () = &mut rerun_notified => {}
                            }
                        }
                        (true, None) => {
                            let mut releases =
                                gateway.locks.releases(Some(Duration::from_secs(60)));
                            tokio::select! {
                                _ = releases.next() => {
                                    super::automation::wake().await;
                                    RECONCILE_COALESCER.request_rerun();
                                }
                                () = &mut rerun_notified => {}
                            }
                        }
                        (false, Some(remaining)) => {
                            tokio::select! {
                                () = tokio::time::sleep(remaining) => {
                                    RECONCILE_COALESCER.request_rerun();
                                }
                                () = &mut rerun_notified => {}
                            }
                        }
                        (false, None) => {}
                    }
                }
            }

            if !RECONCILE_COALESCER.should_continue_or_release() {
                guard.armed = false;
                break;
            }
        }
    });
}

async fn resolve_expected_team_id_for_spec(
    gateway: &AppState,
    spec: &ManagedAppSpec,
) -> Result<String, String> {
    match macos_signing::resolve_signing_node_for(
        gateway,
        &spec.signing_bundle_wire,
        &spec.signing_node_selector,
    )
    .await
    {
        Ok(resolved) => Ok(resolved.team_id),
        Err(err)
            if spec.builtin.is_some()
                && spec.signing_node_selector.is_empty()
                && matches!(err, macos_signing::SignError::NodeUnavailable { .. }) =>
        {
            macos_signing::resolve_signing_team_id(gateway).await
        }
        Err(err) => Err(err.to_string()),
    }
}

/// Runs one complete, strictly error-isolated macOS app auto-delivery reconciliation pass.
///
/// Never returns an error. It pauses automatic rollout (`mac_install_failed`) only after a terminal
/// Station install failure; Commander failures never pause Gateway, Fleet, Signing, or Polar
/// automation.
#[cfg(test)]
pub(crate) async fn reconcile(
    gateway: &AppState,
    local_storage_root: Option<&Path>,
) -> ReconcileReport {
    reconcile_with_options(
        gateway,
        &ReconcileOptions {
            local_storage_root,
            ..ReconcileOptions::default()
        },
    )
    .await
}

/// Runs one error-isolated reconciliation pass with explicit clock/storage/prune options.
pub(crate) async fn reconcile_with_options(
    gateway: &AppState,
    options: &ReconcileOptions<'_>,
) -> ReconcileReport {
    let mut report = ReconcileReport::default();

    // 1. Only run when UpCloud S3 `release_artifact_storage` is configured.
    let storage_cfg = match storage_config::load_config().await {
        Ok(Some(cfg)) => cfg,
        Ok(None) => return report,
        Err(err) => {
            let msg = format!("load release_artifact_storage config: {err}");
            tracing::warn!(error = %msg, "skipping macOS app auto-delivery");
            report.errors.push(msg);
            return report;
        }
    };
    report.s3_configured = true;

    let Some(allowed_host) = storage_cfg
        .destination
        .endpoint
        .host_str()
        .map(str::to_ascii_lowercase)
        .filter(|host| is_valid_public_download_host(host))
    else {
        let msg =
            "release storage endpoint host is not a valid public download hostname".to_owned();
        tracing::warn!(error = %msg, "skipping macOS app auto-delivery");
        report.errors.push(msg);
        return report;
    };

    // 2. Reconcile built-in Orbit apps + enabled configured `release_pipelines` apps independently
    //    so a missing publication or failure on one app never blocks delivery of any other.
    let managed_apps = load_managed_apps(&mut report.errors).await;
    let enrolled_apps: BTreeSet<(String, String)> = match tools::list_orbit_apps().await {
        Ok(rows) => rows.into_iter().map(|t| (t.node, t.package)).collect(),
        Err(err) => {
            let msg = format!("list enrolled Orbit app tools for macOS app auto-delivery: {err}");
            tracing::warn!(error = %msg, "skipping macOS app auto-delivery");
            report.errors.push(msg);
            return report;
        }
    };
    let mut http: Option<reqwest::Client> = None;
    let mut eligible_nodes: Option<Vec<db::Node>> = None;
    let mut shifted_artifact_keys: Vec<ArtifactKey> = Vec::new();

    for spec in &managed_apps {
        let artifact_key = spec.artifact_key.clone();
        let mut app_report = AppReconcileReport::default();

        let target = match target_publication(gateway, spec).await {
            Ok(target) => target,
            Err(msg) => {
                tracing::warn!(app = %spec.target_id, error = %msg, "skipping macOS app auto-delivery");
                app_report.errors.push(msg);
                report.merge_spec(spec, app_report);
                continue;
            }
        };
        let Some(Target {
            publication: latest,
            promoted_meta,
        }) = target
        else {
            report.merge_spec(spec, app_report);
            continue;
        };

        if !is_valid_source_commit(&latest.revision) {
            let msg = format!(
                "latest {} publication revision {:?} is not a 40-hex commit SHA",
                spec.target_id, latest.revision
            );
            tracing::warn!(app = %spec.target_id, error = %msg, "skipping macOS app auto-delivery");
            app_report.errors.push(msg);
            report.merge_spec(spec, app_report);
            continue;
        }

        let paths = match artifact_key.object_paths(&latest.revision, &latest.archive_filename) {
            Ok(paths) if paths.archive_key == latest.archive_key() => paths,
            Ok(_) => {
                let msg = format!(
                    "{} publication s3_prefix {:?} disagrees with canonical layout",
                    spec.target_id, latest.s3_prefix
                );
                tracing::warn!(app = %spec.target_id, error = %msg, "skipping macOS app auto-delivery");
                app_report.errors.push(msg);
                report.merge_spec(spec, app_report);
                continue;
            }
            Err(err) => {
                let msg = format!("invalid {} publication object paths: {err}", spec.target_id);
                tracing::warn!(app = %spec.target_id, error = %msg, "skipping macOS app auto-delivery");
                app_report.errors.push(msg);
                report.merge_spec(spec, app_report);
                continue;
            }
        };

        app_report.target_revision = Some(latest.revision.clone());

        let http_ref = match http.as_ref() {
            Some(client) => client,
            None => match http_client() {
                Ok(client) => http.insert(client),
                Err(err) => {
                    let msg = format!("build hardened S3 HTTP client: {err}");
                    tracing::warn!(error = %msg, "skipping macOS app auto-delivery");
                    app_report.errors.push(msg);
                    report.merge_spec(spec, app_report);
                    return report;
                }
            },
        };

        // A promoted Station takes its metadata from the verified signing run; otherwise resolve
        // the signed bundle bundle_id + release_version (and optional CEF binding for Commander)
        // from the local signing operation (or S3 manifest.json fallback on a fresh Hub).
        let meta = match promoted_meta {
            Some(meta) => Some(meta),
            None => {
                resolve_app_metadata(
                    spec,
                    &storage_cfg,
                    http_ref,
                    &latest,
                    &paths.manifest_key,
                    options.fetch_manifest_fallback,
                )
                .await
            }
        };
        let Some(meta) = meta else {
            let msg = format!(
                "could not resolve verified release_version for {} commit {}",
                spec.target_id, latest.revision
            );
            tracing::warn!(app = %spec.target_id, error = %msg, "skipping macOS app auto-delivery");
            app_report.errors.push(msg);
            report.merge_spec(spec, app_report);
            continue;
        };

        // 3. Discover eligible enrolled macOS nodes once per reconcile pass, then filter by this
        //    app's advertised `app_install_targets` and `node_selector.{names, tags}`.
        let all_nodes = match eligible_nodes.as_deref() {
            Some(nodes) => nodes,
            None => match discover_eligible_macos_nodes(gateway).await {
                Ok(nodes) => eligible_nodes.insert(nodes).as_slice(),
                Err(err) => {
                    let msg = format!("list enrolled nodes for macOS app auto-delivery: {err}");
                    tracing::warn!(error = %msg, "skipping macOS app auto-delivery");
                    app_report.errors.push(msg);
                    report.merge_spec(spec, app_report);
                    return report;
                }
            },
        };
        let target_nodes: Vec<&db::Node> = all_nodes
            .iter()
            .filter(|node| {
                let explicitly_enrolled =
                    enrolled_apps.contains(&(node.name.clone(), spec.package_name.clone()));
                node_matches_app_spec(gateway, node, spec, explicitly_enrolled)
            })
            .collect();

        if target_nodes.is_empty() {
            report.merge_spec(spec, app_report);
            continue;
        }

        // Resolve the trusted Apple Team ID per pipeline BEFORE claiming locks, presigning S3
        // URLs, or iterating target nodes so multi-signer fleets with distinct Team IDs route
        // accurately and transient startup/restart races skip cleanly.
        let team_id = match resolve_expected_team_id_for_spec(gateway, spec).await {
            Ok(team_id) => team_id,
            Err(err) => {
                let msg = format!("macOS app delivery waiting for Apple Team ID readiness: {err}");
                tracing::warn!(
                    app = %spec.target_id,
                    error = %msg,
                    "skipping macOS app auto-delivery"
                );
                app_report.errors.push(msg);
                report.merge_spec(spec, app_report);
                continue;
            }
        };

        let mut pins_shifted = false;
        for node in target_nodes {
            let shifted = reconcile_node(
                gateway,
                &storage_cfg,
                http_ref,
                &allowed_host,
                &team_id,
                spec,
                &node.name,
                &latest,
                &paths.archive_key,
                &meta,
                options,
                &mut app_report,
            )
            .await;
            pins_shifted |= shifted;
        }

        if pins_shifted {
            shifted_artifact_keys.push(artifact_key);
        }
        report.merge_spec(spec, app_report);
    }

    // 4. Best-effort retention prune if any node's installed/previous pins shifted.
    if !shifted_artifact_keys.is_empty()
        && options.prune_on_shift
        && let Some(http_ref) = http.as_ref()
    {
        let prune_report = run_prune_with_config(
            Some(&storage_cfg),
            Some(http_ref),
            &PruneOptions {
                local_storage_root: options.local_storage_root,
                artifact_keys: Some(shifted_artifact_keys),
                now: options.current_time(),
                ..PruneOptions::default()
            },
        )
        .await;
        if !prune_report.errors.is_empty() {
            tracing::warn!(
                errors = ?prune_report.errors,
                "post-delivery release retention prune completed with non-fatal warnings"
            );
        }
    }

    report
}

/// The publication one app delivers in this pass.
struct Target {
    publication: PublicationRecord,
    /// The metadata of a promoted Station, taken from its verified signing run.
    promoted_meta: Option<AppReleaseMeta>,
}

/// The publication `app` delivers: for the macOS Station under an active promotion, the Mini-signed
/// output of the promoted `station-darwin-arm64` build (see [`promoted_station`]); otherwise the latest
/// active publication. Commander and Orbit keep their independent latest-publication delivery.
async fn target_publication(
    gateway: &AppState,
    spec: &ManagedAppSpec,
) -> Result<Option<Target>, String> {
    // The macOS Station destination is retired separately (7D-10); until then a Hub that has never
    // promoted keeps its latest-publication delivery here, exactly as before. Under a promotion only
    // the promoted entry is delivered, and an unreadable promotion delivers nothing.
    if spec.is_station() {
        match promoted::darwin_station().await {
            Ok(Some(entry)) => return promoted_station(gateway, &entry).await.map(Some),
            Ok(None) => {}
            Err(error) => {
                return Err(format!(
                    "{}: macOS Station delivery waits for a readable promotion: {error}",
                    promoted::STATION_NOT_READY
                ));
            }
        }
    }
    let latest = storage_config::list_active_publications(&spec.artifact_key.as_str())
        .await
        .map_err(|err| format!("list active {} publications: {err}", spec.target_id))?
        .into_iter()
        .next();
    Ok(latest.map(|publication| Target {
        publication,
        promoted_meta: None,
    }))
}

/// The Hub-retained Mini-signed Station publication of the promoted `entry`: the active publication
/// at the entry's own `built_at` (a carried build keeps its commit), whose signing Operation is the
/// succeeded retained Agent Station run on the designated signer that signed exactly the entry's
/// unsigned signing input, and whose published digest and size are that run's signed output.
///
/// Never falls back: an unrelated newer publication, an unsigned or unlinked publication, or a
/// signing input or signed output that does not match refuses delivery for this pass.
async fn promoted_station(
    gateway: &AppState,
    entry: &orbit_gateway_projects::github::release::manifest::Artifact,
) -> Result<Target, String> {
    let commit = entry.built_at.as_str();
    let refused = |why: String| {
        format!(
            "{}: promoted macOS Station {commit}: {why}",
            promoted::STATION_NOT_READY
        )
    };
    let publication =
        storage_config::find_publication(&ArtifactKey::macos_station().as_str(), commit)
            .await
            .map_err(|err| refused(format!("read its publication: {err}")))?
            .filter(|publication| publication.pruned_at.is_none())
            .ok_or_else(|| refused("no Hub-retained signed publication".into()))?;
    let operation_id = publication
        .signing_operation_id
        .as_deref()
        .and_then(|id| Uuid::parse_str(id).ok())
        .ok_or_else(|| refused("the publication names no signing Operation".into()))?;
    let operation = db::get_operation(operation_id)
        .await
        .map_err(|err| refused(format!("read signing Operation {operation_id}: {err}")))?
        .ok_or_else(|| refused(format!("signing Operation {operation_id} is missing")))?;
    let caller = macos_signing::hub_caller(gateway)
        .await
        .map_err(|err| refused(format!("Hub signing caller: {err}")))?;
    let signed = macos_signing::verify_retained_station_signing(
        gateway,
        &caller,
        &operation,
        commit,
        &entry.sha256,
    )
    .await
    .map_err(|err| refused(format!("signing provenance does not verify: {err}")))?;
    if !orbit_gateway_core::api::constant_time_eq(
        publication.archive_sha256.as_bytes(),
        signed.signed_sha256.as_str().as_bytes(),
    ) || publication.archive_bytes != signed.signed_bytes
    {
        return Err(refused(
            "the published archive is not the Mini-signed output of its signing Operation".into(),
        ));
    }
    let station_spec = ManagedAppSpec::from_builtin(ApprovedMacApp::Station);
    let meta = extract_meta_from_json(&station_spec, &operation.input)
        .ok_or_else(|| refused("the signing Operation has no valid release_version".into()))?;
    Ok(Target {
        publication,
        promoted_meta: Some(meta),
    })
}

#[derive(Debug, Clone)]
struct AppReleaseMeta {
    bundle_id: String,
    release_version: String,
    expected_cef_runtime: Option<SignedCefRuntimeBinding>,
}

async fn resolve_app_metadata(
    spec: &ManagedAppSpec,
    storage_cfg: &ReleaseStorageConfig,
    http: &reqwest::Client,
    publication: &PublicationRecord,
    manifest_key: &str,
    fetch_manifest_fallback: bool,
) -> Option<AppReleaseMeta> {
    // 1. Primary: signing_operation_id recorded on `release_publications`.
    if let Some(op_id_str) = publication.signing_operation_id.as_deref()
        && let Ok(op_id) = Uuid::parse_str(op_id_str)
        && let Ok(Some(op)) = db::get_operation(op_id).await
        && let Some(meta) = extract_meta_from_json(spec, &op.input)
    {
        return Some(meta);
    }

    // 2. Fallback: latest succeeded `macos.app_sign` operation for this bundle at this commit.
    if let Ok(q) = db::sql(
        "SELECT params
         FROM operations
         WHERE kind = ?1
           AND status = 'succeeded'
           AND json_extract(params, '$.bundle') IN (?2, ?3)
           AND json_extract(params, '$.source_commit') = ?4
         ORDER BY rowid DESC
         LIMIT 1",
    ) && let Ok(Some(row)) = q
        .bind(action::MACOS_APP_SIGN)
        .bind(&spec.signing_bundle_wire)
        .bind(&spec.target_id)
        .bind(&publication.revision)
        .select_one()
        .await
        && let Ok(params_raw) = row.try_get::<String>(0)
        && let Ok(params) = serde_json::from_str::<Value>(&params_raw)
        && let Some(meta) = extract_meta_from_json(spec, &params)
    {
        return Some(meta);
    }

    // 3. Fallback: read S3 commit-marker `manifest.json` metadata when running on a fresh Hub.
    if fetch_manifest_fallback {
        let s3 = storage_cfg.s3(http);
        if let Ok(Some(raw)) = s3.get_object_bytes(manifest_key, MAX_MANIFEST_BYTES).await
            && let Ok(manifest) = serde_json::from_slice::<ReleaseManifest>(&raw)
            && manifest.revision == publication.revision
            && manifest.archive_sha256 == publication.archive_sha256
            && let Some(meta) = extract_meta_from_json(spec, &manifest.metadata)
        {
            return Some(meta);
        }
    }

    None
}

fn extract_meta_from_json(spec: &ManagedAppSpec, value: &Value) -> Option<AppReleaseMeta> {
    let release_version = value
        .get("release_version")
        .and_then(Value::as_str)
        .filter(|v| is_valid_release_version(v))?
        .to_owned();
    let expected_cef_runtime = match value.get("signed_cef_runtime") {
        Some(v) if !v.is_null() => {
            if !spec.allows_cef_runtime() {
                return None;
            }
            let parsed: SignedCefRuntimeBinding = serde_json::from_value(v.clone()).ok()?;
            parsed.validate().ok()?;
            Some(parsed)
        }
        _ => None,
    };
    let bundle_id = match (spec.builtin, value.get("bundle_id")) {
        // Older built-in publication manifests omitted the ID and used the primary identity.
        (Some(app), None) => app.bundle_id().to_owned(),
        (Some(app), Some(v)) => v
            .as_str()
            .filter(|id| app.bundle().accepts_bundle_id(id))?
            .to_owned(),
        (None, Some(v)) => v
            .as_str()
            .filter(|id| is_valid_bundle_identifier(id))?
            .to_owned(),
        (None, None) => return None,
    };
    Some(AppReleaseMeta {
        bundle_id,
        release_version,
        expected_cef_runtime,
    })
}

async fn discover_eligible_macos_nodes(gateway: &AppState) -> db::Result<Vec<db::Node>> {
    let nodes = db::list_nodes(None, i64::MAX as usize).await?;
    let mut eligible: Vec<db::Node> = nodes
        .into_iter()
        .filter(|node| is_eligible_macos_node(gateway, node))
        .collect();
    let signing_node = orbit_gateway_core::macos_signing::signing_node_hint(gateway);
    let canary_nodes = fleet::configured_canary_mac_nodes();
    eligible.sort_by(|a, b| {
        fleet::macos_node_priority(&a.name, &canary_nodes, signing_node.as_deref()).cmp(
            &fleet::macos_node_priority(&b.name, &canary_nodes, signing_node.as_deref()),
        )
    });
    Ok(eligible)
}

fn node_matches_app_spec(
    gateway: &AppState,
    node: &db::Node,
    spec: &ManagedAppSpec,
    explicitly_enrolled: bool,
) -> bool {
    // Only host nodes are discovered here. VMPal guests are Instances, never delivery targets.
    if spec.is_remote_control()
        && (node.platform != "macos" || node.settings.remote_control != Some(true))
    {
        return false;
    }
    let known = gateway.node_states.known_roles(&node.name);
    let capable = if spec.builtin.is_some() {
        // For legacy built-in apps, tolerate older agents that have not populated
        // `app_install_targets` yet during rolling deploy; once populated, require opt-in.
        if known.app_install_targets.is_empty() {
            true
        } else {
            known.supports(MACOS_APP_INSTALL_CAPABILITY)
                && known
                    .app_install_targets
                    .iter()
                    .any(|t| t == &spec.target_id)
        }
    } else {
        known.supports(MACOS_APP_INSTALL_CAPABILITY)
            && (known
                .app_install_targets
                .iter()
                .any(|t| t == &spec.target_id)
                || known.supports(MACOS_APP_INSTALL_TEAM_ANCHOR_CAPABILITY))
    };
    if !capable {
        return false;
    }
    if explicitly_enrolled {
        return true;
    }
    spec.has_delivery_config && spec.node_selector.matches(node, &known)
}

/// Returns `Some(observed_at)` when `node_name` advertises
/// [`MACOS_APP_INSTALL_DRIFT_SCAN_CAPABILITY`] and its latest `NodeState.tools["orbit"]` map omits
/// `spec`, proving the `.app` bundle is absent on disk. Older agents (and fast baseline reports
/// before the first `/Applications` scan) omit the capability and always return `None`.
fn observed_on_disk_drift_at(
    gateway: &AppState,
    node_name: &str,
    spec: &ManagedAppSpec,
) -> Option<DateTime<Utc>> {
    let known = gateway.node_states.known_roles(node_name);
    if !known.supports(MACOS_APP_INSTALL_DRIFT_SCAN_CAPABILITY) {
        return None;
    }
    let state = gateway.node_states.reported(node_name)?;
    let orbit_tools = state.tools.get(tools::ORBIT_MANAGER)?;
    let present =
        orbit_tools.contains_key(&spec.package_name) || orbit_tools.contains_key(&spec.target_id);
    (!present).then_some(state.observed_at)
}

fn is_eligible_macos_node(gateway: &AppState, node: &db::Node) -> bool {
    if node.platform != "macos" || !node.agent || node.seal_key.is_none() {
        return false;
    }
    let Some(hb) = gateway.presence.online_agent(&node.name) else {
        return false;
    };
    // Require a deployed post-baseline Technician build (baseline 13e0444d predates macos.app_install).
    hb.runtime_version
        .as_deref()
        .is_some_and(|sha| is_valid_source_commit(sha) && sha != TRUSTED_BASELINE_SIGNER_COMMIT)
}

async fn mark_deferred_available(
    node_name: &str,
    spec: &ManagedAppSpec,
    commit: &str,
    now: DateTime<Utc>,
    report: &mut AppReconcileReport,
) {
    match tools::ensure_orbit_app_enrolled(
        node_name,
        &spec.package_name,
        spec.display_name.as_deref(),
        now,
    )
    .await
    {
        Ok(tool) => {
            if let Err(err) = tools::mark_orbit_app_available(tool.id, commit, now).await {
                report.errors.push(format!(
                    "mark available version for {node_name}/{}: {err}",
                    spec.package_name
                ));
            }
        }
        Err(err) => {
            report.errors.push(format!(
                "ensure orbit app tool for {node_name}/{}: {err}",
                spec.package_name
            ));
        }
    }
}

async fn record_pre_dispatch_failure(
    node_name: &str,
    spec: &ManagedAppSpec,
    commit: &str,
    error_code: &str,
    now: DateTime<Utc>,
) {
    if let Ok(tool) = tools::ensure_orbit_app_enrolled(
        node_name,
        &spec.package_name,
        spec.display_name.as_deref(),
        now,
    )
    .await
    {
        let verb = if tool.installed_version.is_some() {
            "update"
        } else {
            "install"
        };
        let _ = tools::mark_orbit_app_failed(tool.id, commit, verb, error_code, now).await;
    }
}

async fn settle_succeeded_idempotent_delivery(
    node_name: &str,
    spec: &ManagedAppSpec,
    commit: &str,
    previous_commit: Option<&str>,
    running_relaunch_needed: bool,
    now: DateTime<Utc>,
    report: &mut AppReconcileReport,
) -> bool {
    let package = spec.package_name.as_str();
    match tools::ensure_orbit_app_enrolled(node_name, package, spec.display_name.as_deref(), now)
        .await
    {
        Ok(tool) => match tools::mark_orbit_app_installed(
            tool.id,
            commit,
            previous_commit,
            running_relaunch_needed,
            now,
        )
        .await
        {
            Ok(shifted) => {
                report.installed.push(node_name.to_owned());
                shifted
            }
            Err(err) => {
                report.errors.push(format!(
                    "settle idempotent succeeded delivery for {node_name}/{package}: {err}"
                ));
                false
            }
        },
        Err(err) => {
            report.errors.push(format!(
                "ensure orbit app tool while settling {node_name}/{package}: {err}"
            ));
            false
        }
    }
}

async fn has_open_macos_app_install(
    node_name: &str,
    app_id: &str,
    package: &str,
) -> db::Result<bool> {
    let found = db::sql(
        "SELECT 1 FROM operations
         WHERE node = ?1
           AND kind = ?2
           AND status IN ('queued', 'running')
           AND (json_extract(params, '$.app') = ?3 OR json_extract(params, '$.package') = ?4)
         LIMIT 1",
    )?
    .bind(node_name)
    .bind(action::MACOS_APP_INSTALL)
    .bind(app_id)
    .bind(package)
    .select_one()
    .await?;
    Ok(found.is_some())
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal per-node reconciliation threads storage config, HTTP client, publication, metadata, clock, and report accumulator"
)]
async fn reconcile_node(
    gateway: &AppState,
    storage_cfg: &ReleaseStorageConfig,
    http: &reqwest::Client,
    allowed_host: &str,
    expected_team_id: &str,
    spec: &ManagedAppSpec,
    node_name: &str,
    latest: &PublicationRecord,
    archive_key: &str,
    meta: &AppReleaseMeta,
    options: &ReconcileOptions<'_>,
    report: &mut AppReconcileReport,
) -> bool {
    let app_id = spec.target_id.as_str();
    let package = spec.package_name.as_str();
    let commit = latest.revision.as_str();
    let base_idemp_key = idempotency_key_for_id(app_id, node_name, commit);
    let delivery_lock = delivery_lock_key(node_name, app_id);

    // Load existing Orbit app Tool row, if enrolled.
    let existing = match tools::find_orbit_app(node_name, package).await {
        Ok(row) => row,
        Err(err) => {
            report.errors.push(format!(
                "read Orbit app tool for {node_name}/{package}: {err}"
            ));
            return false;
        }
    };
    let drift_observed_at = observed_on_disk_drift_at(gateway, node_name, spec);
    let on_disk_drift = drift_observed_at.is_some_and(|obs| {
        existing.as_ref().is_some_and(|row| {
            row.installed_version.is_some() && row.installed_at.is_none_or(|inst| obs > inst)
        })
    });

    // 1. Skip already-converged nodes unless on-disk drift proved the `.app` was removed.
    if !on_disk_drift
        && existing.as_ref().is_some_and(|row| {
            row.status == "installed" && row.installed_version.as_deref() == Some(commit)
        })
    {
        report.skipped_up_to_date.push(node_name.to_owned());
        return false;
    }

    // 1b. Pinned apps hold their installed version unless forced (`force = true`), while still
    //     surfacing the newer published revision in `available_version`.
    if !options.force
        && let Some(row) = existing.as_ref()
        && row.pinned
        && row.installed_version.is_some()
    {
        if let Err(err) =
            tools::mark_orbit_app_available(row.id, commit, options.current_time()).await
        {
            report.errors.push(format!(
                "mark available version for pinned {node_name}/{package}: {err}"
            ));
        }
        report.skipped_pinned.push(node_name.to_owned());
        return false;
    }

    // 2. Single-flight: if another task holds the delivery lock for `(node, app)`, skip cleanly
    //    without marking `deferred_busy`.
    if gateway.locks.held(&delivery_lock) {
        report.skipped_in_flight.push(node_name.to_owned());
        return false;
    }

    // Check deterministic idempotency receipt for `(gateway, macos.app_install, base_idemp_key)`.
    let mut idemp_key = base_idemp_key.clone();
    match idb::find(
        IDEMPOTENCY_CALLER,
        action::MACOS_APP_INSTALL,
        &base_idemp_key,
    )
    .await
    {
        Ok(Some(rec)) => match inspect_operation_id(rec.operation_id).await {
            Ok(OpInspect::Open) => {
                report.skipped_in_flight.push(node_name.to_owned());
                return false;
            }
            Ok(OpInspect::SucceededForCommit {
                previous_commit,
                running_relaunch_needed,
                finished_at,
            }) => {
                // Only short-circuit as installed when no newer on-disk drift was observed AFTER
                // both the stored `installed_at` and the previous install finished; otherwise use a
                // repair key so a deleted `.app` actually gets reinstalled.
                let drifted_after_install = on_disk_drift
                    && drift_observed_at.is_some_and(|obs| finished_at.is_none_or(|fin| obs > fin));
                if !drifted_after_install {
                    return settle_succeeded_idempotent_delivery(
                        node_name,
                        spec,
                        commit,
                        previous_commit.as_deref(),
                        running_relaunch_needed,
                        options.current_time(),
                        report,
                    )
                    .await;
                }
                if let Some(obs) = drift_observed_at {
                    idemp_key = format!("{base_idemp_key}:repair:{}", obs.timestamp());
                    match idb::find(IDEMPOTENCY_CALLER, action::MACOS_APP_INSTALL, &idemp_key).await
                    {
                        Ok(Some(repair_rec)) => {
                            match inspect_operation_id(repair_rec.operation_id).await {
                                Ok(OpInspect::Open) => {
                                    report.skipped_in_flight.push(node_name.to_owned());
                                    return false;
                                }
                                Ok(OpInspect::SucceededForCommit {
                                    previous_commit: repair_prev,
                                    running_relaunch_needed: repair_relaunch,
                                    ..
                                }) => {
                                    return settle_succeeded_idempotent_delivery(
                                        node_name,
                                        spec,
                                        commit,
                                        repair_prev.as_deref(),
                                        repair_relaunch,
                                        options.current_time(),
                                        report,
                                    )
                                    .await;
                                }
                                Ok(_) => {}
                                Err(err) => {
                                    report.errors.push(format!(
                                    "inspect repair idempotent operation for {node_name}/{app_id}: {err}"
                                ));
                                    return false;
                                }
                            }
                        }
                        Ok(None) => {}
                        Err(err) => {
                            report.errors.push(format!(
                                "read repair idempotency key for {node_name}/{app_id}: {err}"
                            ));
                            return false;
                        }
                    }
                }
            }
            Ok(_) => {}
            Err(err) => {
                report.errors.push(format!(
                    "inspect idempotent operation for {node_name}/{app_id}: {err}"
                ));
                return false;
            }
        },
        Ok(None) => {}
        Err(err) => {
            report.errors.push(format!(
                "read idempotency key for {node_name}/{app_id}: {err}"
            ));
            return false;
        }
    }

    // Check stale vs active `installing`/`updating` Tool state.
    let mut allow_reclaim_stale_running = false;
    if let Some(row) = existing.as_ref()
        && matches!(row.status.as_str(), "installing" | "updating")
    {
        match has_open_macos_app_install(node_name, app_id, package).await {
            Ok(true) => {
                report.skipped_in_flight.push(node_name.to_owned());
                return false;
            }
            Ok(false) => {
                // Previous operation already terminated or is missing (e.g. crash before release).
                allow_reclaim_stale_running = true;
            }
            Err(err) => {
                report.errors.push(format!(
                    "inspect open operations for {node_name}/{package}: {err}"
                ));
                return false;
            }
        }
    }

    // 2b. A terminal Station failure pauses automatic rollout (`mac_install_failed`): no Mac takes
    //     a Station build until an operator resumes, including later nodes of this same pass,
    //     forced passes and retries after the delivery backoff. Settling a finished Operation
    //     above still runs. Commander delivery stays independent of the pause.
    if spec.is_station() {
        match automation::mac_install_paused().await {
            Ok(false) => {}
            Ok(true) => {
                report.skipped_paused.push(node_name.to_owned());
                return false;
            }
            Err(err) => {
                report.errors.push(format!(
                    "read rollout pause before {node_name}/{app_id} delivery: {err}"
                ));
                return false;
            }
        }
    }

    // 3. Backoff on repeated failure for the SAME `desired_version` (resets immediately on newer
    //    commit or explicit `force = true`).
    if !options.force
        && let Some(row) = existing.as_ref()
        && is_in_failure_backoff(row, commit, options.current_time())
    {
        report.skipped_backoff.push(node_name.to_owned());
        return false;
    }

    // 3b. Per-`(node, app)` 15-minute coalescing cooldown ("Latest-Wins Window"):
    //     First-ever installs (`installed_at.is_none()`), on-disk drift repairs, and forced runs
    //     proceed immediately; upgrades within the cooldown window defer cleanly while recording
    //     `available_version` without burning attempts.
    if !options.force
        && !on_disk_drift
        && let Some(row) = existing.as_ref()
        && let Some(remaining) = cooldown_remaining(row, options.cooldown, options.current_time())
    {
        tracing::debug!(
            node = %node_name,
            app = %app_id,
            installed_version = row.installed_version.as_deref().unwrap_or("none"),
            desired_version = %commit,
            remaining_secs = remaining.as_secs(),
            "deferring macOS app upgrade inside coalescing cooldown window"
        );
        if let Err(err) =
            tools::mark_orbit_app_available(row.id, commit, options.current_time()).await
        {
            report.errors.push(format!(
                "mark available version during cooldown for {node_name}/{package}: {err}"
            ));
        }
        report.cooldown_deferred.push(node_name.to_owned());
        report.record_cooldown_wake(remaining);
        return false;
    }

    // 4. Respect node busy guards (`macos_node_busy` / Polar / signing / agent update / Node lock).
    match node_is_busy_for_app_delivery(gateway, node_name, NodeLockCheck::Include).await {
        Ok(true) => {
            mark_deferred_available(node_name, spec, commit, options.current_time(), report).await;
            report.deferred_busy.push(node_name.to_owned());
            return false;
        }
        Ok(false) => {}
        Err(err) => {
            report
                .errors
                .push(format!("check busy state for {node_name}/{app_id}: {err}"));
            return false;
        }
    }

    // Claim both `Node:<node_name>` and the per-`(node, app)` delivery lock atomically.
    let node_lock = Key::new(ResourceKind::Node, node_name);
    let Ok(claim) = gateway.locks.try_claim([node_lock, delivery_lock.clone()]) else {
        if gateway.locks.held(&delivery_lock) {
            report.skipped_in_flight.push(node_name.to_owned());
        } else {
            mark_deferred_available(node_name, spec, commit, options.current_time(), report).await;
            report.deferred_busy.push(node_name.to_owned());
        }
        return false;
    };

    // Close the TOCTOU window after acquiring `Node:<node_name>`.
    match node_is_busy_for_app_delivery(gateway, node_name, NodeLockCheck::AlreadyHeld).await {
        Ok(true) => {
            drop(claim);
            mark_deferred_available(node_name, spec, commit, options.current_time(), report).await;
            report.deferred_busy.push(node_name.to_owned());
            return false;
        }
        Ok(false) => {}
        Err(err) => {
            drop(claim);
            report.errors.push(format!(
                "recheck busy state for {node_name}/{app_id}: {err}"
            ));
            return false;
        }
    }

    // 5. Mint short-lived 15-minute presigned GET URL with a freshly sampled timestamp right
    //    before sealing `AppInstallOrder`, BEFORE recording any Operation or claiming `tools`.
    let presigned_url = match storage_cfg.s3(http).presign_get_at(
        archive_key,
        PRESIGN_TTL_SECS,
        options.current_time(),
    ) {
        Ok(url) => url,
        Err(err) => {
            drop(claim);
            let redacted = redact_delivery_error(&format!("presign archive download URL: {err}"));
            record_pre_dispatch_failure(
                node_name,
                spec,
                commit,
                ERROR_PRESIGN_FAILED,
                options.current_time(),
            )
            .await;
            report.failed.push((node_name.to_owned(), redacted));
            return false;
        }
    };

    let Some(app_target) = AppInstallTarget::parse(app_id) else {
        drop(claim);
        let redacted =
            redact_delivery_error(&format!("invalid macOS app install target_id {app_id:?}"));
        record_pre_dispatch_failure(
            node_name,
            spec,
            commit,
            orbit_proto::macos_app_install::error_code::VALIDATION_FAILED,
            options.current_time(),
        )
        .await;
        report.failed.push((node_name.to_owned(), redacted));
        return false;
    };
    let order = AppInstallOrder {
        app: app_target,
        source_commit: commit.to_owned(),
        release_version: meta.release_version.clone(),
        download_url: presigned_url.to_string(),
        allowed_download_hosts: vec![allowed_host.to_owned()],
        expected_archive_sha256: latest.archive_sha256.clone(),
        expected_archive_bytes: latest.archive_bytes,
        expected_bundle_id: meta.bundle_id.clone(),
        expected_team_id: expected_team_id.to_owned(),
        expected_cef_runtime: meta.expected_cef_runtime.clone(),
        install_scope: spec.scope,
        restart_if_running: spec.restart_if_running,
    };
    if let Err(err) = order.validate() {
        drop(claim);
        let redacted = redact_delivery_error(&format!("validate AppInstallOrder: {err}"));
        record_pre_dispatch_failure(
            node_name,
            spec,
            commit,
            orbit_proto::macos_app_install::error_code::VALIDATION_FAILED,
            options.current_time(),
        )
        .await;
        report.failed.push((node_name.to_owned(), redacted));
        return false;
    }

    // 6. Atomically record Operation (strictly secret-free params: NEVER stores `download_url`),
    //    bind deterministic idempotency key, ensure the `tools` row exists, and claim
    //    `status = 'installing' | 'updating'`.
    let op_input = json!({
        "app": app_id,
        "package": package,
        "source_commit": commit,
        "release_version": meta.release_version,
        "expected_archive_sha256": latest.archive_sha256,
        "expected_archive_bytes": latest.archive_bytes,
        "install_scope": spec.scope.as_str(),
        "idempotency_key": idemp_key,
    });
    let fingerprint = format!("{app_id}:{node_name}:{commit}:{}", latest.archive_sha256);

    let admitted = db::transaction(async |_| {
        // An earlier installation in this pass may have taken long enough for the Mac to opt out.
        if spec.is_remote_control()
            && !db::get_node(node_name).await?.is_some_and(|node| {
                node.agent && node.platform == "macos" && node.settings.remote_control == Some(true)
            })
        {
            return Ok(None);
        }
        // Fence a pause written by a concurrent failure since the check above.
        if spec.is_station() && automation::mac_install_paused().await? {
            return Ok(None);
        }
        if let Some(existing_rec) =
            idb::find(IDEMPOTENCY_CALLER, action::MACOS_APP_INSTALL, &idemp_key).await?
            && db::get_operation(existing_rec.operation_id)
                .await?
                .is_some_and(|op| op.status.is_open())
        {
            return Ok(None);
        }
        let claim_now = options.current_time();
        let tool = tools::ensure_orbit_app_enrolled(
            node_name,
            package,
            spec.display_name.as_deref(),
            claim_now,
        )
        .await?;
        if !on_disk_drift
            && tool.status == "installed"
            && tool.installed_version.as_deref() == Some(commit)
        {
            return Ok(None);
        }
        if !options.force && tool.pinned && tool.installed_version.is_some() {
            return Ok(None);
        }
        if matches!(tool.status.as_str(), "installing" | "updating") && !allow_reclaim_stale_running
        {
            return Ok(None);
        }
        let operation_verb = if tool.installed_version.is_some() {
            "update"
        } else {
            "install"
        };

        let op = idb::unkeyed(operations::record(
            node_name,
            action::MACOS_APP_INSTALL,
            op_input,
        ))
        .await?;
        idb::store(
            &NewRecord {
                caller: IDEMPOTENCY_CALLER,
                scope: action::MACOS_APP_INSTALL,
                key: &idemp_key,
                fingerprint: &fingerprint,
                secret_verifier: None,
                operation_id: op.id,
            },
            claim_now,
        )
        .await?;
        let claimed = tools::claim_orbit_app_delivery(
            tool.id,
            commit,
            allow_reclaim_stale_running,
            claim_now,
        )
        .await?;
        if !claimed {
            return Err(laravel::Error::msg(
                "concurrent delivery claimed Orbit app tools row",
            ));
        }
        Ok(Some((op, tool.id, operation_verb)))
    })
    .await;

    let (op, tool_id, operation_verb) = match admitted {
        Ok(Some(admitted)) => admitted,
        Ok(None) => {
            drop(claim);
            report.skipped_in_flight.push(node_name.to_owned());
            return false;
        }
        Err(err) => {
            drop(claim);
            report.errors.push(format!(
                "admit delivery operation for {node_name}/{app_id}: {err}"
            ));
            return false;
        }
    };

    let op_id = op.id;
    let op_id_str = op_id.to_string();
    let target_node = node_name.to_owned();

    // 7. Dispatch sealed `macos.app_install` order to the agent while holding `claim`.
    let settled = operations::run_held_and_wait(gateway, op, claim, move |state| async move {
        let params = serde_json::to_value(&order).map_err(|err| {
            JobError::coded(
                orbit_proto::macos_app_install::error_code::VALIDATION_FAILED,
                format!("serialize AppInstallOrder: {err}"),
            )
        })?;
        let order_id = operations::step_order_id(action::MACOS_APP_INSTALL, "install");
        let reply = operations::send_order_receipt(
            &state,
            &target_node,
            action::MACOS_APP_INSTALL,
            params,
            order_id,
        )
        .await;
        match reply {
            Ok(action_result) if action_result.ok => {
                let receipt: AppInstallReceipt = serde_json::from_value(action_result.output)
                    .map_err(|err| {
                        JobError::coded(
                            ERROR_BAD_RECEIPT,
                            redact_delivery_error(&format!("malformed AppInstallReceipt: {err}")),
                        )
                    })?;
                if let Err(msg) = receipt.validate_against(&order) {
                    return Err(JobError::coded(
                        ERROR_BAD_RECEIPT,
                        redact_delivery_error(&msg),
                    ));
                }
                serde_json::to_value(&receipt)
                    .map_err(|err| JobError::coded(ERROR_BAD_RECEIPT, err.to_string()))
            }
            Ok(action_result) => {
                let code = action_result
                    .error_code
                    .as_deref()
                    .unwrap_or(orbit_proto::ACTION_FAILED);
                let raw_msg = action_result
                    .error
                    .as_deref()
                    .unwrap_or("macos.app_install failed");
                Err(JobError::coded(code, redact_delivery_error(raw_msg)))
            }
            Err(err) => Err(JobError::coded(
                err.code(),
                redact_delivery_error(err.message()),
            )),
        }
    })
    .await;

    // 8. Update `tools` row based on settled Operation outcome using a freshly sampled settlement
    //    timestamp so long downloads never shrink backoff windows.
    let settled_now = options.current_time();
    match settled {
        Ok(finished_op) if finished_op.status == Status::Succeeded => {
            let receipt = finished_op
                .result
                .as_ref()
                .and_then(|val| serde_json::from_value::<AppInstallReceipt>(val.clone()).ok());
            let receipt_prev = receipt.as_ref().and_then(|r| r.previous_commit.as_deref());
            let relaunch_needed = receipt.as_ref().is_some_and(|r| r.running_relaunch_needed);
            let outcome_str = receipt.as_ref().map_or("installed", |r| r.outcome.as_str());

            match tools::mark_orbit_app_installed(
                tool_id,
                commit,
                receipt_prev,
                relaunch_needed,
                settled_now,
            )
            .await
            {
                Ok(shifted) => {
                    tracing::info!(
                        node = %node_name,
                        app = %app_id,
                        package = %package,
                        commit = %commit,
                        operation_id = %op_id_str,
                        outcome = %outcome_str,
                        running_relaunch_needed = relaunch_needed,
                        "delivered signed macOS app bundle"
                    );
                    record_delivery_audit(
                        node_name,
                        app_id,
                        commit,
                        op_id,
                        "succeeded",
                        None,
                        None,
                        json!({
                            "app": app_id,
                            "package": package,
                            "commit": commit,
                            "release_version": meta.release_version,
                            "outcome": outcome_str,
                            "running_relaunch_needed": relaunch_needed,
                        }),
                    )
                    .await;
                    report.installed.push(node_name.to_owned());
                    shifted
                }
                Err(err) => {
                    report.errors.push(format!(
                        "mark_orbit_app_installed for {node_name}/{package}: {err}"
                    ));
                    false
                }
            }
        }
        Ok(finished_op) => {
            let raw_err = finished_op
                .error
                .as_deref()
                .unwrap_or("macos.app_install failed");
            let redacted = redact_delivery_error(raw_err);
            let error_code = finished_op
                .error_code
                .as_deref()
                .unwrap_or(orbit_proto::ACTION_FAILED);
            tracing::warn!(
                node = %node_name,
                app = %app_id,
                package = %package,
                commit = %commit,
                operation_id = %op_id_str,
                error_code = %error_code,
                error = %redacted,
                "macOS app delivery failed"
            );
            if let Err(err) = tools::mark_orbit_app_failed(
                tool_id,
                commit,
                operation_verb,
                error_code,
                settled_now,
            )
            .await
            {
                report.errors.push(format!(
                    "mark_orbit_app_failed for {node_name}/{package}: {err}"
                ));
            }
            record_delivery_audit(
                node_name,
                app_id,
                commit,
                op_id,
                "failed",
                Some(error_code),
                Some(&redacted),
                json!({
                    "app": app_id,
                    "package": package,
                    "commit": commit,
                    "release_version": meta.release_version,
                }),
            )
            .await;
            if spec
                .builtin
                .is_some_and(|app| pauses_fleet_rollout(app, error_code))
            {
                match db::transaction(async |_| {
                    automation::pause_mac_install(node_name, commit, error_code).await
                })
                .await
                {
                    Ok(_) => {}
                    Err(err) => report.errors.push(format!(
                        "pause rollout after {node_name}/{app_id} install failure: {err}"
                    )),
                }
            }
            report.failed.push((node_name.to_owned(), redacted));
            false
        }
        Err(join_err) => {
            let redacted = redact_delivery_error(&format!(
                "macOS app delivery task terminated unexpectedly: {join_err}"
            ));
            let _ = tools::mark_orbit_app_failed(
                tool_id,
                commit,
                operation_verb,
                orbit_proto::ACTION_FAILED,
                settled_now,
            )
            .await;
            report.failed.push((node_name.to_owned(), redacted));
            false
        }
    }
}

/// Whether a settled `macos.app_install` failure must durably pause automatic rollout.
///
/// Only a Station install pauses, and only on a terminal archive, signature, swap, state or
/// receipt failure. Commander delivery stays independent of fleet rollout, and download, busy,
/// offline or pre-Station agent (`validation.failed`) failures retry through the delivery
/// backoff instead.
fn pauses_fleet_rollout(app: ApprovedMacApp, error_code: &str) -> bool {
    use orbit_proto::macos_app_install::error_code as code;
    app == ApprovedMacApp::Station
        && matches!(
            error_code,
            code::DOWNLOAD_MISMATCH
                | code::ARCHIVE_INVALID
                | code::VERIFY_FAILED
                | code::SWAP_FAILED
                | code::STATE_FAILED
                | code::POLICY_VIOLATION
                | ERROR_BAD_RECEIPT
        )
}

fn is_in_failure_backoff(row: &tools::Tool, target_commit: &str, now: DateTime<Utc>) -> bool {
    if row.status != "failed"
        || row.desired_version.as_deref() != Some(target_commit)
        || row.delivery_attempts < i64::from(MAX_IMMEDIATE_ATTEMPTS)
    {
        return false;
    }
    let backoff_delta =
        TimeDelta::from_std(FAILURE_BACKOFF).unwrap_or_else(|_| TimeDelta::minutes(15));
    now - row.updated_at < backoff_delta
}

/// Returns the remaining coalescing cooldown before `(node, app)` may auto-upgrade again, or
/// `None` if this is a first-ever install (`installed_at.is_none()`), the stored `installed_at`
/// is skewed into the future (`now < installed_at`), or the cooldown has elapsed.
fn cooldown_remaining(
    row: &tools::Tool,
    cooldown: Duration,
    now: DateTime<Utc>,
) -> Option<Duration> {
    if cooldown.is_zero() {
        return None;
    }
    let installed_at = row.installed_at?;
    if now < installed_at {
        return None;
    }
    let cooldown_delta = TimeDelta::from_std(cooldown).ok()?;
    let elapsed = now - installed_at;
    if elapsed >= cooldown_delta {
        return None;
    }
    let remaining = (cooldown_delta - elapsed).to_std().ok()?;
    (!remaining.is_zero()).then_some(remaining)
}

async fn node_is_busy_for_app_delivery(
    gateway: &AppState,
    node_name: &str,
    lock_check: NodeLockCheck,
) -> db::Result<bool> {
    if fleet::macos_node_busy(gateway, node_name, lock_check).await? {
        return Ok(true);
    }
    if let Some(agent_tool) =
        tools::find(node_name, tools::ORBIT_MANAGER, tools::AGENT_PACKAGE).await?
        && matches!(agent_tool.status.as_str(), "installing" | "updating")
    {
        return Ok(true);
    }
    Ok(false)
}

enum OpInspect {
    Missing,
    Open,
    SucceededForCommit {
        previous_commit: Option<String>,
        running_relaunch_needed: bool,
        finished_at: Option<DateTime<Utc>>,
    },
    EndedOther,
}

async fn inspect_operation_id(id: Uuid) -> db::Result<OpInspect> {
    let Some(op) = db::get_operation(id).await? else {
        return Ok(OpInspect::Missing);
    };
    if op.status.is_open() {
        return Ok(OpInspect::Open);
    }
    if op.status == Status::Succeeded {
        let prev = op
            .result
            .as_ref()
            .and_then(|v| v.get("previous_commit"))
            .and_then(Value::as_str)
            .filter(|s| is_valid_source_commit(s))
            .map(str::to_owned);
        let running_relaunch_needed = op
            .result
            .as_ref()
            .and_then(|v| v.get("running_relaunch_needed"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        return Ok(OpInspect::SucceededForCommit {
            previous_commit: prev,
            running_relaunch_needed,
            finished_at: op.finished_at,
        });
    }
    Ok(OpInspect::EndedOther)
}

/// Strips query parameters, fragments, and embedded credentials from every HTTP(S) URL in `raw`,
/// then applies `orbit_redact::redact_credentials` so presigned S3 URLs and tokens can NEVER reach
/// `operations.error`, `activities`, or logs.
#[must_use]
pub(crate) fn redact_delivery_error(raw: &str) -> String {
    let urls_scrubbed = scrub_urls_in_text(raw);
    let redacted = orbit_redact::redact_credentials(&urls_scrubbed);
    truncate_utf8(&redacted, MAX_STORED_ERROR_BYTES)
}

fn scrub_urls_in_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;

    while let Some(idx) = find_next_url_scheme(rest) {
        out.push_str(&rest[..idx]);
        let after = &rest[idx..];
        let end = after
            .find(|c: char| {
                c.is_whitespace() || matches!(c, '"' | '\'' | ')' | ']' | '}' | '>' | ',' | ';')
            })
            .unwrap_or(after.len());
        let token = &after[..end];
        out.push_str(&redact_download_url(token));
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

fn find_next_url_scheme(text: &str) -> Option<usize> {
    let https = text.find("https://");
    let http = text.find("http://");
    match (https, http) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

fn truncate_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut cut = max_bytes;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    text[..cut].to_owned()
}

#[expect(
    clippy::too_many_arguments,
    reason = "audit helper mirrors NewActivity columns directly"
)]
async fn record_delivery_audit(
    node_name: &str,
    app_id: &str,
    commit: &str,
    operation_id: Uuid,
    status: &'static str,
    error_code: Option<&str>,
    message: Option<&str>,
    properties: Value,
) {
    let target_id = format!("{node_name}:{app_id}:{commit}");
    if let Err(err) = activities::insert(&NewActivity {
        request_id: Uuid::new_v4().to_string(),
        command: AUDIT_COMMAND.into(),
        method: "SYSTEM".into(),
        path: AUDIT_PATH.into(),
        status,
        http_status: None,
        error_code: error_code.map(str::to_owned),
        message: message.map(str::to_owned),
        caller_node: None,
        caller_ip: None,
        target_node: Some(node_name.to_owned()),
        target_type: Some("macos_app_delivery".into()),
        target_id: Some(target_id),
        operation_id: Some(operation_id.to_string()),
        duration_ms: 0,
        properties,
        created_at: Utc::now(),
    })
    .await
    {
        tracing::debug!(%err, "failed to record macOS app delivery audit activity");
    }
}

#[cfg(test)]
mod tests;
