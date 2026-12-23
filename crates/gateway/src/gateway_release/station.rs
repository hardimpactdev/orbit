//! Automatic Hub Linux Agent Station (`conn-server`) discovery, UpCloud S3 mirroring, max-5
//! retention pruning, presigned URL minting, and scoped Linux Station rollout.
//!
//! Architecture & invariants:
//! - Runs strictly error-isolated, non-blocking, and single-flight coalesced so Station sync
//!   errors never delay or pause Gateway, Agent, macOS Signing, or Polar automation.
//! - Discovers newer green Linux Station builds (`orbit-station-<sha>-linux-x86_64.tar.gz` +
//!   `.sha256`) on `builds-main` independently of Gateway/Agent commits, so a Conn Server-only
//!   merge on `main` rolls out automatically without rebuilding `orbit-agent` or restarting Gateway.
//! - Verifies exact byte count, streaming SHA-256 against the `.sha256` sidecar, and archive
//!   structure (`gzip` + `tar`, single top-level directory containing executable `conn-server`,
//!   `chrome.json`, `sdk-host/index.mjs`, with zero symlinks, hard links, or path traversal)
//!   before streaming to UpCloud S3 (`ArtifactKey::linux_station()`) and pruning to max-5 revisions
//!   while protecting active and node-reported pins.
//! - Mints ephemeral 35-minute (`2100`s) SigV4 presigned GET URLs strictly at `node.converge`
//!   dispatch time; raw SigV4 query signatures are NEVER persisted to SQLite (`operations`,
//!   `operation_steps`, `activities`) or emitted in logs.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{self, Read as _};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use axum::http::StatusCode;
use chrono::{DateTime, TimeDelta, Utc};
use orbit_gateway_core::converge::{StationRollout, host_station_rollout, station_rollout};
use orbit_gateway_core::db::{self, Status, activities::NewActivity};
#[cfg(test)]
use orbit_gateway_core::locks::ResourceKind;
use orbit_gateway_core::release_storage::{
    ArtifactKey, MULTIPART_CHUNK_BYTES, PruneOptions, PublicationRecord, PublishOutcome,
    PublishRequest, ReleaseStorageConfig, config, http_client, publish_artifact_with_options,
    run_prune_with_config,
};
use orbit_proto::station::{MAX_STATION_BYTES, StationIdentity, StationPin};
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio::time;
use uuid::Uuid;

use super::automation::promoted;
use crate::AppState;
use crate::github::release::{Binary, CHECK_TIMEOUT, Download, Platform};

/// The oldest Linux Station commit Hub may pin, mirror or roll back to: the merge of PR #540, the first `main`
/// commit whose Conn Server carries the complete saved-folder reader and launch stack.
///
/// Station artifacts are commit-addressed, so the floor is a commit identity, never a version: a Station is at or
/// above the floor only when its commit equals this one or descends from it on `refs/heads/main`. Conn Server's
/// Cargo version (`0.7.7`) stays the same across rolling builds and never satisfies the floor on its own.
pub(crate) const STATION_FLOOR_COMMIT: &str = "a89625ca6d5dfee7b1d223e574b3644ee67f89e4";

/// Presigned GET URL validity window minted at `node.converge` dispatch time (35 minutes).
pub(crate) const STATION_PRESIGN_TTL_SECS: u64 = 35 * 60;

const AUDIT_COMMAND: &str = "gateway:station-delivery:sync";
const AUDIT_PATH: &str = "/api/v1/gateway/release-automation";

/// Upper bound on tar entries inspected during Hub sanity verification.
const MAX_ARCHIVE_INSPECT_ENTRIES: usize = 100_000;
/// Upper bound on decompressed tar bytes scanned during Hub sanity verification (`2 * MAX_STATION_BYTES`).
const MAX_DECOMPRESSED_ARCHIVE_BYTES: u64 = MAX_STATION_BYTES.saturating_mul(2);

/// Initial backoff after a failed or non-advancing Station converge attempt on a node.
const BACKOFF_INITIAL: Duration = Duration::from_secs(60);
/// Maximum capped backoff between retries for a single node on the same target digest.
const BACKOFF_MAX: Duration = Duration::from_secs(30 * 60);
/// Retry delay when an eligible Linux node is temporarily busy.
const BUSY_RETRY_DELAY: Duration = Duration::from_secs(30);
/// Retry delay after a transient GitHub or S3 error.
const SOURCE_ERROR_RETRY_DELAY: Duration = Duration::from_secs(60);
/// Delay before re-reading a node whose Station rollout waits on the Technician: a deferred Conn
/// Server, or a fresh report that cannot show the Station.
const OBSERVE_RETRY_DELAY: Duration = Duration::from_secs(60);

/// Process-local single-flight coordinator for background Linux Station sync & rollout.
///
/// Mirrors `app_delivery::SingleFlightCoalescer`:
/// - Cold `try_enter` claims `in_flight` without storing a stale `Notify` permit so the first
///   `RetryAfter` sleep is never woken spuriously at 0s.
/// - Concurrent wakes mark `dirty` and notify only when a worker is already in flight.
/// - A `Drop` [`PanicGuard`] releases `in_flight` on panic so background sync can never wedge.
struct ReconcileCoordinator {
    in_flight: AtomicBool,
    dirty: AtomicBool,
    wake: Notify,
    backoff: Mutex<RolloutBackoff>,
}

impl ReconcileCoordinator {
    fn new() -> Self {
        Self {
            in_flight: AtomicBool::new(false),
            dirty: AtomicBool::new(false),
            wake: Notify::new(),
            backoff: Mutex::new(RolloutBackoff::default()),
        }
    }

    fn try_enter(&self) -> bool {
        if self
            .in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            return true;
        }
        self.dirty.store(true, Ordering::Release);
        self.wake.notify_one();
        self.in_flight
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    fn notify_if_in_flight(&self) {
        if self.in_flight.load(Ordering::Acquire) {
            self.dirty.store(true, Ordering::Release);
            self.wake.notify_one();
        }
    }

    fn should_continue_or_release(&self) -> bool {
        if self.dirty.swap(false, Ordering::AcqRel) {
            return true;
        }
        self.in_flight.store(false, Ordering::Release);
        self.dirty.load(Ordering::Acquire)
            && self
                .in_flight
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
    }

    /// Drives the single-flight worker loop once [`Self::try_enter`] returned `true`.
    async fn run_loop<F, Fut>(&self, mut pass: F)
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = ReconcileOutcome>,
    {
        struct PanicGuard<'a> {
            coord: &'a ReconcileCoordinator,
            armed: bool,
        }
        impl Drop for PanicGuard<'_> {
            fn drop(&mut self) {
                if self.armed {
                    self.coord.in_flight.store(false, Ordering::Release);
                }
            }
        }
        let mut guard = PanicGuard {
            coord: self,
            armed: true,
        };

        loop {
            self.dirty.store(false, Ordering::Release);
            let outcome = pass().await;
            if let ReconcileOutcome::RetryAfter(delay) = outcome {
                let wake_notified = self.wake.notified();
                tokio::pin!(wake_notified);
                wake_notified.as_mut().enable();
                if !self.dirty.load(Ordering::Acquire) {
                    tokio::select! {
                        () = time::sleep(delay) => {}
                        () = &mut wake_notified => {}
                    }
                }
                continue;
            }
            if !self.should_continue_or_release() {
                guard.armed = false;
                break;
            }
        }
    }
}

static COORDINATOR: OnceLock<ReconcileCoordinator> = OnceLock::new();

fn coordinator() -> &'static ReconcileCoordinator {
    COORDINATOR.get_or_init(ReconcileCoordinator::new)
}

/// Process-local floor verdicts per Station commit: whether it is [`STATION_FLOOR_COMMIT`] or descends from it on
/// `refs/heads/main`. Ancestry on protected `main` is immutable, so a verdict never expires; only a definite answer
/// is cached, never a lookup error.
fn floor_verdicts() -> &'static Mutex<HashMap<String, bool>> {
    static VERDICTS: OnceLock<Mutex<HashMap<String, bool>>> = OnceLock::new();
    VERDICTS.get_or_init(Mutex::default)
}

/// The known floor verdict for `commit`: `Some(true)` at or above [`STATION_FLOOR_COMMIT`], `Some(false)` below it,
/// `None` when not yet verified.
fn floor_verdict(commit: &str) -> Option<bool> {
    if commit == STATION_FLOOR_COMMIT {
        return Some(true);
    }
    floor_verdicts()
        .lock()
        .expect("station floor verdict lock")
        .get(commit)
        .copied()
}

fn record_floor_verdict(commit: &str, at_or_above: bool) {
    floor_verdicts()
        .lock()
        .expect("station floor verdict lock")
        .insert(commit.to_owned(), at_or_above);
}

/// Whether `commit` is at or above [`STATION_FLOOR_COMMIT`], asking `meets_floor` (commit ancestry on `main`) only
/// when no verdict is cached, and caching a definite answer. A lookup error caches nothing.
async fn check_floor<F, Fut>(commit: &str, meets_floor: &mut F) -> Result<bool, String>
where
    F: FnMut(String) -> Fut,
    Fut: Future<Output = Result<bool, String>>,
{
    if let Some(verdict) = floor_verdict(commit) {
        return Ok(verdict);
    }
    let verdict = meets_floor(commit.to_owned()).await?;
    record_floor_verdict(commit, verdict);
    Ok(verdict)
}

/// Production floor check: `commit` equals [`STATION_FLOOR_COMMIT`] or descends from it on `refs/heads/main`.
async fn station_meets_floor(
    github_api: &str,
    release: &super::Service,
    commit: &str,
) -> Result<bool, String> {
    if commit == STATION_FLOOR_COMMIT {
        return Ok(true);
    }
    time::timeout(
        CHECK_TIMEOUT,
        release
            .source
            .is_same_or_descendant_on_main(github_api, commit, STATION_FLOOR_COMMIT),
    )
    .await
    .unwrap_or(Err(crate::github::GitHubError::Unavailable))
    .map_err(|err| err.to_string())
}

/// Refuses a downloaded Linux Station archive when an active promotion is in place and the archive
/// is not the promoted `station-linux-x86_64` build with the promoted digest: a tampered or
/// replaced asset or another commit is never mirrored under a promotion, and an unreadable active
/// promotion fails closed. Before the Hub's first promotion, downloads pass unchanged.
async fn check_promoted_station(
    commit: &str,
    download: Option<Download>,
) -> Result<Option<Download>, String> {
    let Some(download) = download else {
        return Ok(None);
    };
    let Some(approved) = promoted::linux_station().await? else {
        return Ok(Some(download));
    };
    if approved.built_at != commit {
        return Err(format!(
            "station.not_promoted: Linux Station {commit} is not the promoted build {}",
            approved.built_at
        ));
    }
    if !orbit_gateway_core::api::constant_time_eq(
        approved.sha256.as_bytes(),
        download.sha256.as_bytes(),
    ) {
        return Err(format!(
            "station.promoted_digest_mismatch: Linux Station {commit} downloaded with SHA-256 {}, not the promoted {}",
            download.sha256, approved.sha256
        ));
    }
    Ok(Some(download))
}

/// Which Linux Station commit to mirror: when a promotion is active, the approved
/// `station-linux-x86_64` entry while no unpruned publication of it is retained (otherwise None),
/// whatever newer legacy builds were mirrored before the first promotion; when no promotion is
/// active, falls back to `legacy` (latest green on `builds-main`). An unreadable active promotion
/// fails closed and never falls back to `legacy`.
async fn station_to_mirror_with<F, Fut>(legacy: F) -> Result<Option<String>, String>
where
    F: FnOnce() -> Fut,
    Fut: Future<Output = Result<Option<String>, String>>,
{
    match promoted::linux_station().await? {
        Some(approved) => {
            let key = ArtifactKey::linux_station().as_str();
            match approved_publication(&key, &approved.built_at).await {
                Ok(Some(_)) => Ok(None),
                Ok(None) => Ok(Some(approved.built_at)),
                Err(err) => Err(format!(
                    "load promoted linux/station publication {}: {err}",
                    approved.built_at
                )),
            }
        }
        None => legacy().await,
    }
}

/// The approved `station-linux-x86_64` build to mirror when a promotion is active, or `Ok(None)`
/// while unpromoted. An unreadable active promotion fails closed.
#[cfg(test)]
async fn approved_station_to_mirror() -> Result<Option<String>, String> {
    station_to_mirror_with(async || Ok(None)).await
}

/// The unpruned publication of the Linux Station built at `commit`, if it is retained.
async fn approved_publication(
    artifact_key: &str,
    commit: &str,
) -> Result<Option<PublicationRecord>, config::LedgerError> {
    Ok(config::find_publication(artifact_key, commit)
        .await?
        .filter(|record| record.pruned_at.is_none()))
}

fn below_floor_message(commit: &str) -> String {
    format!(
        "station.below_floor: refusing to pin or roll back to Linux Station {commit}: it is not {STATION_FLOOR_COMMIT} \
         (the reader-capable Station floor) or a descendant of it on main"
    )
}

/// Signals any in-flight Linux Station reconciler that a relevant GitHub webhook arrived.
/// Never spawns tasks, performs network I/O, or stores a stale permit when idle.
pub(crate) fn notify_webhook() {
    coordinator().notify_if_in_flight();
}

/// Triggers a non-blocking, single-flight coalesced, error-isolated Linux Station sync & rollout
/// pass. Safe to call on every `builds-main` webhook wakeup and periodic automation tick.
pub(crate) fn spawn_reconcile(gateway: AppState, release: super::Service) {
    let coord = coordinator();
    if !coord.try_enter() {
        return;
    }

    laravel::task::spawn(async move {
        let coord = coordinator();
        coord
            .run_loop(|| reconcile_once(&gateway, &release, &coord.backoff))
            .await;
    });
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReconcileOutcome {
    Idle,
    RetryAfter(Duration),
}

/// Per-node rollout attempt and exponential failure backoff state.
#[derive(Debug, Default)]
pub(crate) struct RolloutBackoff {
    nodes: HashMap<String, NodeRolloutState>,
}

#[derive(Debug, Clone)]
struct NodeRolloutState {
    target_digest: String,
    last_op_id: Option<Uuid>,
    consecutive_failures: u32,
    next_retry_at: Option<DateTime<Utc>>,
}

impl RolloutBackoff {
    fn clear_node(&mut self, node: &str) {
        self.nodes.remove(node);
    }

    fn reset_if_target_changed(&mut self, node: &str, target_digest: &str) {
        if self
            .nodes
            .get(node)
            .is_some_and(|st| st.target_digest != target_digest)
        {
            self.nodes.remove(node);
        }
    }

    fn last_op_id(&self, node: &str) -> Option<Uuid> {
        self.nodes.get(node).and_then(|st| st.last_op_id)
    }

    fn next_retry_at(&self, node: &str) -> Option<DateTime<Utc>> {
        self.nodes.get(node).and_then(|st| st.next_retry_at)
    }

    fn record_admitted(&mut self, node: &str, target_digest: &str, op_id: Uuid) {
        let entry = self
            .nodes
            .entry(node.to_owned())
            .or_insert_with(|| NodeRolloutState {
                target_digest: target_digest.to_owned(),
                last_op_id: None,
                consecutive_failures: 0,
                next_retry_at: None,
            });
        entry.target_digest = target_digest.to_owned();
        entry.last_op_id = Some(op_id);
        entry.next_retry_at = None;
    }

    fn record_failure(&mut self, node: &str, target_digest: &str, now: DateTime<Utc>) -> Duration {
        let entry = self
            .nodes
            .entry(node.to_owned())
            .or_insert_with(|| NodeRolloutState {
                target_digest: target_digest.to_owned(),
                last_op_id: None,
                consecutive_failures: 0,
                next_retry_at: None,
            });
        if entry.target_digest != target_digest {
            entry.target_digest = target_digest.to_owned();
            entry.consecutive_failures = 0;
        }
        entry.last_op_id = None;
        entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
        let shift = entry.consecutive_failures.saturating_sub(1).min(10);
        let factor = 1_u32.checked_shl(shift).unwrap_or(u32::MAX);
        let delay = BACKOFF_INITIAL.saturating_mul(factor).min(BACKOFF_MAX);
        let delta = TimeDelta::from_std(delay).unwrap_or_else(|_| TimeDelta::minutes(30));
        entry.next_retry_at = Some(now + delta);
        delay
    }
}

/// Why [`mint_active_station_pin`] could not mint a verified Linux Station pin.
///
/// Every variant is a visible, named outcome: callers decide whether the missing pin is fatal
/// (a new development instance needs one) or tolerable (an existing instance keeps its Station).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StationPinError {
    /// UpCloud S3 release artifact storage is not configured on this Gateway.
    StorageUnconfigured,
    /// The active promotion does not list `station-linux-x86_64` or its stored manifest is missing:
    /// no Linux Station entry is approved, and no other version source is consulted.
    Unpromoted(String),
    /// S3 storage is configured, but no active (or approved) Linux Station release is published there yet.
    NotPublished,
    /// The published archive of the approved commit is not the promoted entry's digest.
    DigestMismatch(String),
    /// The active Linux Station publication row does not form a valid Station identity.
    InvalidPublication(String),
    /// The active Linux Station commit is older than [`STATION_FLOOR_COMMIT`]: Hub never pins it.
    BelowFloor(String),
    /// Hub could not verify that the active Linux Station commit is at or above
    /// [`STATION_FLOOR_COMMIT`] (GitHub unavailable), so it pins nothing this time.
    FloorUnverified(String),
    /// Storage configuration, the publication ledger or presigning failed.
    Failed(String),
}

impl StationPinError {
    /// Stable machine-readable code for this outcome.
    pub(crate) fn code(&self) -> &'static str {
        match self {
            Self::StorageUnconfigured => "station.storage_unconfigured",
            Self::Unpromoted(_) => "station.unpromoted",
            Self::NotPublished => "station.not_published",
            Self::DigestMismatch(_) => "station.promoted_digest_mismatch",
            Self::InvalidPublication(_) => "station.invalid_publication",
            Self::BelowFloor(_) => "station.below_floor",
            Self::FloorUnverified(_) => "station.floor_unverified",
            Self::Failed(_) => "station.pin_failed",
        }
    }

    /// Whether Gateway simply has no verified, floor-satisfying Linux Station release to offer, as
    /// opposed to a fault reading or signing one. The converge then carries no `station`: existing
    /// Instances keep their installed Station and a new Instance fails with
    /// `conn.station_release_missing`.
    pub(crate) fn is_unavailable(&self) -> bool {
        matches!(
            self,
            Self::StorageUnconfigured
                | Self::Unpromoted(_)
                | Self::NotPublished
                | Self::BelowFloor(_)
                | Self::FloorUnverified(_)
        )
    }
}

impl std::fmt::Display for StationPinError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::StorageUnconfigured => f.write_str(
                "station.storage_unconfigured: UpCloud S3 release artifact storage is not configured, so Gateway has no verified Linux Station release",
            ),
            Self::Unpromoted(message) => write!(
                f,
                "station.unpromoted: Gateway has no approved Linux Station release: {message}"
            ),
            Self::NotPublished => f.write_str(
                "station.not_published: the promoted Linux Station release has not been published to S3 yet",
            ),
            Self::DigestMismatch(message) => {
                write!(f, "station.promoted_digest_mismatch: {message}")
            }
            Self::InvalidPublication(revision) => write!(
                f,
                "station.invalid_publication: active Linux Station publication {revision} is invalid"
            ),
            Self::BelowFloor(commit) => f.write_str(&below_floor_message(commit)),
            Self::FloorUnverified(commit) => write!(
                f,
                "station.floor_unverified: Linux Station {commit} is not yet verified to be at or above the \
                 reader-capable Station floor {STATION_FLOOR_COMMIT}"
            ),
            Self::Failed(message) => write!(f, "station.pin_failed: {message}"),
        }
    }
}

impl std::error::Error for StationPinError {}

/// Mints a fresh ephemeral 35-minute SigV4 presigned GET [`StationPin`] for the S3-published Linux
/// Station release: under an active promotion, strictly the promoted `station-linux-x86_64` entry;
/// before the Hub's first promotion, the latest active S3 publication.
///
/// Returns [`StationPinError::StorageUnconfigured`] when UpCloud S3 storage is not configured,
/// [`StationPinError::Unpromoted`] when an active promotion does not list a Linux Station or its
/// manifest is missing, [`StationPinError::NotPublished`] when the target release is not retained
/// in S3 yet, and [`StationPinError::DigestMismatch`] when the promoted publication's digest does
/// not match: never a silent empty result and never another publication under a promotion. The
/// active commit must be at or above [`STATION_FLOOR_COMMIT`] by commit ancestry:
/// [`StationPinError::BelowFloor`] when it predates the floor, [`StationPinError::FloorUnverified`]
/// when its ancestry cannot be verified right now.
///
/// Called strictly at `node.converge` dispatch time so raw SigV4 query signatures are NEVER stored
/// in SQLite (`operations`, `operation_steps`, `activities`) or emitted in logs.
pub(crate) async fn mint_active_station_pin(
    github_api: &str,
) -> Result<StationPin, StationPinError> {
    mint_active_station_pin_at(Utc::now(), async |commit| {
        let release = super::service()
            .await
            .map_err(|err| format!("load Gateway release service: {err}"))?;
        station_meets_floor(github_api, &release, &commit).await
    })
    .await
}

/// Planning and dispatch use the same promotion and digest checks. Only dispatch
/// needs the signing credentials and a short-lived URL.
async fn active_station_publication()
-> Result<(PublicationRecord, StationIdentity), StationPinError> {
    let approved = promoted::linux_station().await.map_err(|message| {
        if message.starts_with(promoted::RELEASE_MISSING) {
            StationPinError::Unpromoted(message)
        } else {
            StationPinError::Failed(message)
        }
    })?;
    let key = ArtifactKey::linux_station().as_str();
    let record = match &approved {
        Some(approved) => approved_publication(&key, &approved.built_at)
            .await
            .map_err(|err| {
                StationPinError::Failed(format!("load promoted Linux Station publication: {err}"))
            })?
            .ok_or(StationPinError::NotPublished)?,
        None => config::latest_active_publication(&key)
            .await
            .map_err(|err| {
                StationPinError::Failed(format!("load active Linux Station publication: {err}"))
            })?
            .ok_or(StationPinError::NotPublished)?,
    };
    let identity = record
        .station_identity()
        .ok_or_else(|| StationPinError::InvalidPublication(record.revision.clone()))?;
    if let Some(approved) = &approved
        && !orbit_gateway_core::api::constant_time_eq(
            identity.sha256.as_bytes(),
            approved.sha256.as_bytes(),
        )
    {
        return Err(StationPinError::DigestMismatch(format!(
            "Linux Station {} is published with SHA-256 {}, not the promoted {}",
            identity.commit, identity.sha256, approved.sha256
        )));
    }
    Ok((record, identity))
}

pub(crate) async fn station_target(
    node: &db::Node,
    observed: Option<&orbit_proto::state::NodeState>,
) -> Result<Option<StationIdentity>, String> {
    let host = observed
        .and_then(|s| s.station_observation.as_ref())
        .is_some_and(|o| o.host.is_some());
    let runtime = node
        .roles
        .iter()
        .any(|r| r.status != "removing" && r.role == "app-dev");
    if !node.agent
        || node.platform != "linux"
        || !(host || runtime)
        || !config::is_configured()
            .await
            .map_err(|err| err.to_string())?
    {
        return Ok(None);
    }
    match active_station_publication().await {
        Ok((_, identity)) => Ok(Some(identity)),
        Err(err) if err.is_unavailable() => Ok(None),
        Err(err) => Err(err.to_string()),
    }
}

pub(crate) async fn mint_active_station_pin_at<F, Fut>(
    now: DateTime<Utc>,
    mut meets_floor: F,
) -> Result<StationPin, StationPinError>
where
    F: FnMut(String) -> Fut,
    Fut: Future<Output = Result<bool, String>>,
{
    let cfg = config::load_config()
        .await
        .map_err(|err| StationPinError::Failed(format!("load release artifact storage: {err}")))?
        .ok_or(StationPinError::StorageUnconfigured)?;
    let (record, identity) = active_station_publication().await?;
    match check_floor(&identity.commit, &mut meets_floor).await {
        Ok(true) => {}
        Ok(false) => return Err(StationPinError::BelowFloor(identity.commit)),
        Err(err) => {
            tracing::warn!(commit = %identity.commit, %err, "could not verify Linux Station against its floor");
            return Err(StationPinError::FloorUnverified(identity.commit));
        }
    }
    let http =
        http_client().map_err(|err| StationPinError::Failed(format!("build S3 client: {err}")))?;
    let presigned = cfg
        .s3(&http)
        .presign_get_at(&record.archive_key(), STATION_PRESIGN_TTL_SECS, now)
        .map_err(|err| StationPinError::Failed(format!("presign Linux Station archive: {err}")))?;
    let pin = StationPin {
        identity,
        url: presigned.into(),
    };
    pin.validate()
        .map_err(|err| StationPinError::Failed(format!("invalid Linux Station pin: {err}")))?;
    Ok(pin)
}

async fn verify_station_retained_owned(
    storage_cfg: &ReleaseStorageConfig,
    http: &reqwest::Client,
    record: PublicationRecord,
) -> Result<(), String> {
    verify_station_retained(&storage_cfg.s3(http), &record).await
}

/// Confirms one retained Linux Station publication is still fetchable from S3: its immutable
/// archive and `manifest.json` exist, and the archive has exactly the recorded byte count.
async fn verify_station_retained(
    s3: &orbit_gateway_core::release_storage::S3Client<'_>,
    record: &PublicationRecord,
) -> Result<(), String> {
    let archive_key = record.archive_key();
    match s3.head_object(&archive_key).await {
        Ok(Some(head)) if head.content_length == record.archive_bytes => {}
        Ok(Some(head)) => {
            return Err(format!(
                "retained Linux Station archive {archive_key} has {} bytes, expected {}",
                head.content_length, record.archive_bytes
            ));
        }
        Ok(None) => {
            return Err(format!(
                "retained Linux Station archive {archive_key} is missing from S3"
            ));
        }
        Err(err) => {
            return Err(format!(
                "check retained Linux Station archive {archive_key}: {err}"
            ));
        }
    }
    let manifest_key = record.manifest_key();
    match s3.head_object(&manifest_key).await {
        Ok(Some(_)) => Ok(()),
        Ok(None) => Err(format!(
            "retained Linux Station manifest {manifest_key} is missing from S3"
        )),
        Err(err) => Err(format!(
            "check retained Linux Station manifest {manifest_key}: {err}"
        )),
    }
}

/// Sanity-checks a downloaded Linux Station `.tar.gz` archive on Hub before S3 publication:
/// - non-empty and within [`MAX_STATION_BYTES`],
/// - valid gzip + tar archive with `<= MAX_ARCHIVE_INSPECT_ENTRIES` entries and decompressed
///   stream `<= MAX_DECOMPRESSED_ARCHIVE_BYTES`,
/// - zero symlinks, hard links, device/FIFO entries, absolute paths, or `..` traversal,
/// - single safe top-level directory containing all required Station files matching the agent's
///   `runtime::station::REQUIRED_FILES` contract: executable regular `conn-server`, regular
///   `chrome.json`, `sdk-host/index.mjs`, `sdk-host/drivers/claude.mjs`, and
///   `sdk-host/node_modules/@anthropic-ai/claude-agent-sdk/package.json`.
pub(crate) fn verify_station_archive(path: &Path) -> Result<(), String> {
    verify_station_archive_with_limit(path, MAX_DECOMPRESSED_ARCHIVE_BYTES)
}

fn verify_station_archive_with_limit(path: &Path, max_decompressed: u64) -> Result<(), String> {
    let meta = fs::metadata(path).map_err(|e| format!("stat station archive: {e}"))?;
    if meta.len() == 0 || meta.len() > MAX_STATION_BYTES {
        return Err(format!(
            "station archive size {} is outside 1..={MAX_STATION_BYTES}",
            meta.len()
        ));
    }

    let file =
        io::BufReader::new(fs::File::open(path).map_err(|e| format!("open station archive: {e}"))?);
    let gz = flate2::bufread::GzDecoder::new(file).take(max_decompressed.saturating_add(1));
    let mut archive = tar::Archive::new(gz);

    let mut top_dir: Option<String> = None;
    let mut total_entry_bytes: u64 = 0;
    let mut has_conn_server = false;
    let mut has_chrome_json = false;
    let mut has_sdk_host_index = false;
    let mut has_sdk_host_claude = false;
    let mut has_sdk_host_pkg = false;

    for (count, entry) in archive
        .entries()
        .map_err(|e| format!("read station tar archive: {e}"))?
        .enumerate()
    {
        if count >= MAX_ARCHIVE_INSPECT_ENTRIES {
            return Err(format!(
                "station archive exceeds {MAX_ARCHIVE_INSPECT_ENTRIES} entries"
            ));
        }
        let entry = entry.map_err(|e| format!("read station tar entry: {e}"))?;
        let kind = entry.header().entry_type();
        if kind == tar::EntryType::XGlobalHeader {
            continue;
        }
        if kind.is_symlink() || kind.is_hard_link() {
            return Err("station archive contains forbidden link entry".into());
        }
        if !matches!(
            kind,
            tar::EntryType::Regular | tar::EntryType::Continuous | tar::EntryType::Directory
        ) {
            return Err(format!(
                "station archive contains unsupported entry type {kind:?}"
            ));
        }

        total_entry_bytes = total_entry_bytes.saturating_add(entry.size());
        if total_entry_bytes > max_decompressed {
            return Err(format!(
                "station archive decompressed content exceeds {max_decompressed} bytes"
            ));
        }

        let entry_path = entry
            .path()
            .map_err(|e| format!("invalid station tar entry path: {e}"))?;
        let mut parts: Vec<&str> = Vec::new();
        for component in entry_path.components() {
            match component {
                Component::Normal(part) => {
                    let s = part.to_str().ok_or_else(|| {
                        "station archive entry path is not valid UTF-8".to_owned()
                    })?;
                    if s.is_empty()
                        || s == "."
                        || s == ".."
                        || s.contains(['/', '\\'])
                        || s.bytes().any(|b| b == 0 || b.is_ascii_control())
                    {
                        return Err(format!(
                            "station archive contains invalid path segment {s:?}"
                        ));
                    }
                    parts.push(s);
                }
                Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err("station archive contains path traversal or absolute entry".into());
                }
            }
        }

        let Some(&first) = parts.first() else {
            if kind == tar::EntryType::Directory {
                continue;
            }
            return Err("station archive contains unnamed non-directory entry".into());
        };
        if parts.len() == 1 && kind != tar::EntryType::Directory {
            return Err(format!(
                "station archive top-level entry {first:?} is not a directory"
            ));
        }

        match &top_dir {
            None => top_dir = Some(first.to_owned()),
            Some(existing) if existing == first => {}
            Some(existing) => {
                return Err(format!(
                    "station archive has multiple top-level directories ({existing} and {first})"
                ));
            }
        }

        if matches!(kind, tar::EntryType::Regular | tar::EntryType::Continuous) && parts.len() >= 2
        {
            let size = entry.size();
            let rel = &parts[1..];
            if rel == ["conn-server"] {
                let mode = entry
                    .header()
                    .mode()
                    .map_err(|e| format!("read conn-server mode: {e}"))?;
                if size == 0 || (mode & 0o111) == 0 {
                    return Err("station archive conn-server must be a non-empty executable".into());
                }
                has_conn_server = true;
            } else if rel == ["chrome.json"] {
                if size == 0 {
                    return Err("station archive chrome.json is empty".into());
                }
                has_chrome_json = true;
            } else if rel == ["sdk-host", "index.mjs"] {
                if size == 0 {
                    return Err("station archive sdk-host/index.mjs is empty".into());
                }
                has_sdk_host_index = true;
            } else if rel == ["sdk-host", "drivers", "claude.mjs"] {
                if size == 0 {
                    return Err("station archive sdk-host/drivers/claude.mjs is empty".into());
                }
                has_sdk_host_claude = true;
            } else if rel
                == [
                    "sdk-host",
                    "node_modules",
                    "@anthropic-ai",
                    "claude-agent-sdk",
                    "package.json",
                ]
            {
                if size == 0 {
                    return Err(
                        "station archive sdk-host/node_modules/@anthropic-ai/claude-agent-sdk/package.json is empty"
                            .into(),
                    );
                }
                has_sdk_host_pkg = true;
            }
        }
    }

    // Drain any trailing gzip bytes within the bounded cap to verify gzip integrity and catch
    // oversized padding bombs past the tar EOF marker.
    let mut bounded = archive.into_inner();
    io::copy(&mut bounded, &mut io::sink())
        .map_err(|e| format!("finish reading station gzip stream: {e}"))?;
    if bounded.limit() == 0 {
        return Err(format!(
            "station archive decompressed stream exceeds {max_decompressed} bytes"
        ));
    }

    if top_dir.is_none() {
        return Err("station archive is empty".into());
    }
    if !has_conn_server {
        return Err("station archive is missing executable conn-server".into());
    }
    if !has_chrome_json {
        return Err("station archive is missing chrome.json".into());
    }
    if !has_sdk_host_index {
        return Err("station archive is missing sdk-host/index.mjs".into());
    }
    if !has_sdk_host_claude {
        return Err("station archive is missing sdk-host/drivers/claude.mjs".into());
    }
    if !has_sdk_host_pkg {
        return Err(
            "station archive is missing sdk-host/node_modules/@anthropic-ai/claude-agent-sdk/package.json"
                .into(),
        );
    }
    Ok(())
}

/// Verified local Linux Station archive ready for immutable UpCloud S3 publication.
pub(crate) struct VerifiedStationArchive {
    pub commit: String,
    pub filename: String,
    pub path: PathBuf,
    pub sha256: String,
    pub bytes: u64,
}

/// Summary returned by one Linux Station discovery + mirror + rollout pass.
#[derive(Debug, Default)]
pub(crate) struct ReconcileReport {
    pub mirrored_commit: Option<String>,
    pub active_commit: Option<String>,
    pub admitted_operations: Vec<(String, Uuid)>,
    pub skipped_converged: Vec<String>,
    pub skipped_busy: Vec<String>,
    pub skipped_offline: Vec<String>,
    pub skipped_backoff: Vec<String>,
    /// Nodes whose host runs the active Station while a running Instance's Conn Server still
    /// waits for an idle restart onto it.
    pub deferred: Vec<String>,
    /// Nodes whose fresh report cannot show the Station (an unreadable install or an unknown state).
    pub skipped_unknown: Vec<String>,
    /// Where each eligible Linux node stands against the active Station this pass.
    pub states: BTreeMap<String, StationRollout>,
    pub retry_after: Option<Duration>,
    pub errors: Vec<String>,
    /// The active release was not promoted because a selected or carried-forward retained
    /// artifact is not fetchable from S3.
    pub promotion_refused: bool,
}

impl ReconcileReport {
    fn outcome(&self) -> ReconcileOutcome {
        match self.retry_after {
            Some(delay) => ReconcileOutcome::RetryAfter(delay),
            None => ReconcileOutcome::Idle,
        }
    }

    /// Whether the active Station has reached every eligible Linux node: each is verified
    /// current, with no running Instance deferred on an older Station. A matching host digest alone
    /// never completes the rollout.
    pub fn complete(&self) -> bool {
        self.active_commit.is_some()
            && !self.promotion_refused
            && self.states.values().all(|s| *s == StationRollout::Current)
    }

    /// How many eligible nodes are in `state`.
    fn count(&self, state: StationRollout) -> usize {
        self.states.values().filter(|s| **s == state).count()
    }
}

fn current_time(fixed_now: Option<DateTime<Utc>>) -> DateTime<Utc> {
    fixed_now.unwrap_or_else(Utc::now)
}

async fn reconcile_once(
    gateway: &AppState,
    release: &super::Service,
    backoff: &Mutex<RolloutBackoff>,
) -> ReconcileOutcome {
    match super::automation::state().await {
        Ok(state) if state.running() => {}
        Ok(_) => return ReconcileOutcome::Idle,
        Err(err) => {
            tracing::warn!(%err, "linux station sync: could not read release automation state");
            return ReconcileOutcome::Idle;
        }
    }

    let storage_cfg = match config::load_config().await {
        Ok(Some(cfg)) => cfg,
        Ok(None) => {
            tracing::debug!(
                "linux station sync skipped: UpCloud S3 release artifact storage is not configured"
            );
            return ReconcileOutcome::Idle;
        }
        Err(err) => {
            tracing::warn!(%err, "linux station sync: could not load release artifact storage config");
            return ReconcileOutcome::RetryAfter(SOURCE_ERROR_RETRY_DELAY);
        }
    };

    let http = match http_client() {
        Ok(client) => client,
        Err(err) => {
            tracing::warn!(%err, "linux station sync: could not build hardened S3 HTTP client");
            return ReconcileOutcome::RetryAfter(SOURCE_ERROR_RETRY_DELAY);
        }
    };

    let report = reconcile_with(
        gateway,
        backoff,
        None,
        // Once a promotion is active, mirror the approved Linux Station whenever it is not
        // retained yet (whatever the newest legacy publication is). Before the Hub's first
        // promotion, fall back to latest-green on `builds-main`. The reader floor and digest
        // checks still apply.
        async |previous| {
            station_to_mirror_with(async || {
                time::timeout(
                    CHECK_TIMEOUT,
                    release
                        .source
                        .newer_green_station(&gateway.github_api, previous.as_deref()),
                )
                .await
                .unwrap_or(Err(crate::github::GitHubError::Unavailable))
                .map_err(|err| err.to_string())
            })
            .await
        },
        async |commit, staging_dir| {
            let download = release
                .source
                .download(
                    &gateway.github_api,
                    Binary::Station(Platform::LinuxX86_64),
                    &commit,
                    &staging_dir,
                )
                .await
                .map_err(|err| err.to_string())?;
            check_promoted_station(&commit, download).await
        },
        |verified| publish_and_prune_linux_station(gateway, &storage_cfg, &http, verified, None),
        |record| verify_station_retained_owned(&storage_cfg, &http, record),
        async |commit| station_meets_floor(&gateway.github_api, release, &commit).await,
    )
    .await;

    if !report.errors.is_empty() {
        tracing::warn!(
            active_commit = ?report.active_commit,
            mirrored_commit = ?report.mirrored_commit,
            admitted = report.admitted_operations.len(),
            errors = ?report.errors,
            "linux station sync completed with non-fatal warnings"
        );
    } else if report.mirrored_commit.is_some()
        || !report.admitted_operations.is_empty()
        || !report.deferred.is_empty()
        || !report.skipped_unknown.is_empty()
    {
        tracing::info!(
            active_commit = ?report.active_commit,
            mirrored_commit = ?report.mirrored_commit,
            admitted = report.admitted_operations.len(),
            skipped_converged = report.skipped_converged.len(),
            skipped_busy = report.skipped_busy.len(),
            skipped_offline = report.skipped_offline.len(),
            current = report.count(StationRollout::Current),
            deferred = report.count(StationRollout::Deferred),
            missing = report.count(StationRollout::Missing),
            outdated = report.count(StationRollout::Outdated),
            failed = report.count(StationRollout::Failed),
            unknown = report.count(StationRollout::Unknown),
            rollout_complete = report.complete(),
            "linux station sync completed"
        );
    }

    report.outcome()
}

async fn publish_and_prune_linux_station(
    gateway: &AppState,
    storage_cfg: &ReleaseStorageConfig,
    http: &reqwest::Client,
    verified: VerifiedStationArchive,
    fixed_now: Option<DateTime<Utc>>,
) -> Result<PublicationRecord, String> {
    let s3 = storage_cfg.s3(http);
    let outcome = publish_artifact_with_options(
        &s3,
        &PublishRequest {
            artifact_key: ArtifactKey::linux_station(),
            revision: &verified.commit,
            archive_filename: &verified.filename,
            archive_path: &verified.path,
            expected_sha256: &verified.sha256,
            expected_bytes: verified.bytes,
            signing_operation_id: None,
            metadata: json!({
                "source": "builds-main",
                "platform": Platform::LinuxX86_64.as_str(),
                "commit": &verified.commit,
            }),
        },
        MULTIPART_CHUNK_BYTES,
        current_time(fixed_now),
    )
    .await
    .map_err(|err| format!("publish linux/station to S3: {err}"))?;

    let (outcome_label, archive_key, record) = match outcome {
        PublishOutcome::Published { paths, record, .. } => ("published", paths.archive_key, record),
        PublishOutcome::AlreadyPublished { paths, record, .. } => {
            ("already_published", paths.archive_key, record)
        }
    };

    let prune_report = run_prune_with_config(
        Some(storage_cfg),
        Some(http),
        &PruneOptions {
            artifact_keys: Some(vec![ArtifactKey::linux_station()]),
            newly_published: Some((ArtifactKey::linux_station(), verified.commit.clone())),
            now: current_time(fixed_now),
            node_states: Some(&gateway.node_states),
            ..PruneOptions::default()
        },
    )
    .await;

    let pruned_s3_revisions: usize = prune_report
        .artifacts
        .iter()
        .map(|a| a.pruned_s3_revisions.len())
        .sum();
    if !prune_report.errors.is_empty() {
        tracing::warn!(
            commit = %verified.commit,
            pruned_s3_revisions,
            errors = ?prune_report.errors,
            "linux station S3 retention prune reported non-fatal warnings"
        );
    }

    record_sync_audit(
        &verified.commit,
        "succeeded",
        None,
        None,
        json!({
            "outcome": outcome_label,
            "archive_key": archive_key,
            "sha256": &verified.sha256,
            "bytes": verified.bytes,
            "pruned_s3_revisions": pruned_s3_revisions,
        }),
    )
    .await;

    Ok(record)
}

/// Core injectable discovery + verification + S3 mirror + scoped Station rollout pass.
///
/// Pass `fixed_now: None` in production so each stage (publish, prune, node freshness, backoff)
/// samples a fresh `Utc::now()`, or `Some(ts)` in deterministic tests.
///
/// Before promoting the active Linux Station to any node, `verify_retained` must confirm that the
/// selected release and every carried-forward retained release are fetchable from S3. Any
/// unfetchable artifact refuses the promotion for this pass with a visible error.
///
/// `meets_floor` answers whether a commit is [`STATION_FLOOR_COMMIT`] or descends from it on
/// `main`. A discovered candidate below the floor is never mirrored, and an active publication
/// below the floor (a rollback past it) is never promoted: both are refused with
/// `station.below_floor`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn reconcile_with<F1, F2, F3, F4, F5, Fut1, Fut2, Fut3, Fut4, Fut5>(
    gateway: &AppState,
    backoff: &Mutex<RolloutBackoff>,
    fixed_now: Option<DateTime<Utc>>,
    newer_station: F1,
    download_station: F2,
    mut publish_station: F3,
    mut verify_retained: F4,
    mut meets_floor: F5,
) -> ReconcileReport
where
    F5: FnMut(String) -> Fut5,
    Fut5: Future<Output = Result<bool, String>>,
    F1: FnOnce(Option<String>) -> Fut1,
    Fut1: Future<Output = Result<Option<String>, String>>,
    F2: FnOnce(String, PathBuf) -> Fut2,
    Fut2: Future<Output = Result<Option<Download>, String>>,
    F3: FnMut(VerifiedStationArchive) -> Fut3,
    Fut3: Future<Output = Result<PublicationRecord, String>>,
    F4: FnMut(PublicationRecord) -> Fut4,
    Fut4: Future<Output = Result<(), String>>,
{
    let mut report = ReconcileReport::default();
    let artifact_key = ArtifactKey::linux_station().as_str();

    let mut active = match config::latest_active_publication(&artifact_key).await {
        Ok(record) => record,
        Err(err) => {
            report
                .errors
                .push(format!("load active linux/station publication: {err}"));
            merge_retry(&mut report.retry_after, SOURCE_ERROR_RETRY_DELAY);
            return report;
        }
    };

    // 1. Ask which Linux Station to mirror (in production, the approved entry while it is not
    //    retained). A candidate below the reader-capable floor is never mirrored, so it can never
    //    become active.
    let previous_commit = active.as_ref().map(|r| r.revision.clone());
    let candidate = match newer_station(previous_commit.clone()).await {
        Ok(Some(commit)) if previous_commit.as_deref() != Some(commit.as_str()) => {
            match check_floor(&commit, &mut meets_floor).await {
                Ok(true) => Some(commit),
                Ok(false) => {
                    let message = below_floor_message(&commit);
                    record_sync_audit(
                        &commit,
                        "failed",
                        Some("station.below_floor"),
                        Some(&message),
                        json!({"stage": "mirror", "floor": STATION_FLOOR_COMMIT}),
                    )
                    .await;
                    report.errors.push(message);
                    None
                }
                Err(err) => {
                    report.errors.push(format!(
                        "station.floor_unverified: check Linux Station {commit} against floor {STATION_FLOOR_COMMIT}: {err}"
                    ));
                    merge_retry(&mut report.retry_after, SOURCE_ERROR_RETRY_DELAY);
                    None
                }
            }
        }
        Ok(_) => None,
        Err(err) => {
            report
                .errors
                .push(format!("inspect builds-main for Linux Station: {err}"));
            merge_retry(&mut report.retry_after, SOURCE_ERROR_RETRY_DELAY);
            None
        }
    };
    if let Some(commit) = candidate {
        match mirror_candidate(&commit, download_station, &mut publish_station).await {
            Ok(Some(record)) => {
                report.mirrored_commit = Some(commit);
                active = Some(record);
            }
            Ok(None) => {
                report.errors.push(format!(
                    "station archive for {commit} vanished before download"
                ));
                merge_retry(&mut report.retry_after, SOURCE_ERROR_RETRY_DELAY);
            }
            Err(err) => {
                record_sync_audit(
                    &commit,
                    "failed",
                    Some("station.sync_failed"),
                    Some(&err),
                    json!({"stage": "mirror"}),
                )
                .await;
                report.errors.push(err);
                merge_retry(&mut report.retry_after, SOURCE_ERROR_RETRY_DELAY);
            }
        }
    }

    // Under an active promotion, the rollout target is strictly the publication of the promoted
    // `station-linux-x86_64` entry (a carried entry keeps its own build commit), never the newest
    // publication: an unreadable active promotion, or an approved build not retained with its
    // promoted digest, rolls out nothing. Before the Hub's first promotion, the latest active
    // publication is rolled out.
    let approved = match promoted::linux_station().await {
        Ok(approved) => approved,
        Err(err) => {
            report.errors.push(format!(
                "station.unpromoted: refusing to roll out Linux Station: {err}"
            ));
            report.promotion_refused = true;
            merge_retry(&mut report.retry_after, SOURCE_ERROR_RETRY_DELAY);
            return report;
        }
    };
    let active = match &approved {
        Some(approved) => match active {
            Some(record) if record.revision == approved.built_at => record,
            _ => match approved_publication(&artifact_key, &approved.built_at).await {
                Ok(Some(record)) => record,
                Ok(None) => {
                    report.errors.push(format!(
                        "station.not_published: the promoted Linux Station {} is not retained in S3; rolling out nothing",
                        approved.built_at
                    ));
                    report.promotion_refused = true;
                    return report;
                }
                Err(err) => {
                    report.errors.push(format!(
                        "load promoted linux/station publication {}: {err}",
                        approved.built_at
                    ));
                    merge_retry(&mut report.retry_after, SOURCE_ERROR_RETRY_DELAY);
                    return report;
                }
            },
        },
        None => {
            let Some(record) = active else {
                return report;
            };
            record
        }
    };
    let Some(identity) = active.station_identity() else {
        report.errors.push(format!(
            "active linux/station publication {} is invalid",
            active.revision
        ));
        return report;
    };
    if let Some(approved) = &approved
        && !orbit_gateway_core::api::constant_time_eq(
            identity.sha256.as_bytes(),
            approved.sha256.as_bytes(),
        )
    {
        let message = format!(
            "station.promoted_digest_mismatch: refusing to roll out Linux Station {}: it is published with SHA-256 {}, not the promoted {}",
            identity.commit, identity.sha256, approved.sha256
        );
        record_sync_audit(
            &identity.commit,
            "failed",
            Some("station.promoted_digest_mismatch"),
            Some(&message),
            json!({"stage": "promote"}),
        )
        .await;
        report.errors.push(message);
        report.promotion_refused = true;
        return report;
    }
    report.active_commit = Some(identity.commit.clone());
    let target_digest = identity.digest();

    // 2. Refuse to promote, or roll back to, an active Linux Station below the reader-capable
    //    floor: the floor is the commit identity [`STATION_FLOOR_COMMIT`], never a version.
    match check_floor(&identity.commit, &mut meets_floor).await {
        Ok(true) => {}
        Ok(false) => {
            let message = below_floor_message(&identity.commit);
            record_sync_audit(
                &identity.commit,
                "failed",
                Some("station.below_floor"),
                Some(&message),
                json!({"stage": "promote", "floor": STATION_FLOOR_COMMIT}),
            )
            .await;
            report.errors.push(message);
            report.promotion_refused = true;
            return report;
        }
        Err(err) => {
            report.errors.push(format!(
                "station.floor_unverified: refusing to promote Linux Station {} until it is verified against floor {STATION_FLOOR_COMMIT}: {err}",
                identity.commit
            ));
            report.promotion_refused = true;
            merge_retry(&mut report.retry_after, SOURCE_ERROR_RETRY_DELAY);
            return report;
        }
    }

    // 3. Refuse promotion unless the selected release and every carried-forward retained release
    //    are still fetchable from S3, so no node is pointed at, or falls back to, a missing archive.
    let retained = match config::list_active_publications(&artifact_key).await {
        Ok(records) => records,
        Err(err) => {
            report
                .errors
                .push(format!("list retained linux/station publications: {err}"));
            merge_retry(&mut report.retry_after, SOURCE_ERROR_RETRY_DELAY);
            return report;
        }
    };
    let mut to_verify = vec![active.clone()];
    to_verify.extend(retained.into_iter().filter(|r| r.id != active.id));
    let mut unfetchable = Vec::new();
    for record in to_verify {
        if let Err(err) = verify_retained(record).await {
            unfetchable.push(err);
        }
    }
    if !unfetchable.is_empty() {
        let message = format!(
            "station.retention_unverified: refusing to promote Linux Station {}: {}",
            identity.commit,
            unfetchable.join("; ")
        );
        record_sync_audit(
            &identity.commit,
            "failed",
            Some("station.retention_unverified"),
            Some(&message),
            json!({"stage": "promote", "unfetchable": unfetchable.len()}),
        )
        .await;
        report.errors.push(message);
        report.promotion_refused = true;
        merge_retry(&mut report.retry_after, SOURCE_ERROR_RETRY_DELAY);
        return report;
    }

    // 4. One scoped order can advance either consumer or both.
    let nodes = match db::list_nodes(None, i64::MAX as usize).await {
        Ok(nodes) => nodes,
        Err(err) => {
            report
                .errors
                .push(format!("list nodes for Linux Station rollout: {err}"));
            merge_retry(&mut report.retry_after, SOURCE_ERROR_RETRY_DELAY);
            return report;
        }
    };

    for node in nodes {
        if !node.agent || node.platform != "linux" {
            continue;
        }
        let app = node
            .roles
            .iter()
            .any(|r| r.role == "app-dev" && r.status != "removing");
        let online = gateway.presence.is_online(&node.name);
        let last = gateway.node_states.latest(&node.name);
        let host = host_station_rollout(&identity.sha256, last.as_ref());
        if !app && host.is_none() {
            continue;
        }
        let observed = last.filter(|_| online);
        let runtime = app.then(|| station_rollout(&target_digest, observed.as_ref()));
        let station = if !online {
            StationRollout::Unknown
        } else if let Some(work) = runtime.filter(|r| r.needs_converge()) {
            work
        } else if let Some(work) = host.filter(|r| r.needs_converge()) {
            work
        } else if host == Some(StationRollout::Unknown) {
            StationRollout::Unknown
        } else {
            runtime.unwrap_or(StationRollout::Current)
        };
        report.states.insert(node.name.clone(), station);
        match station {
            StationRollout::Current => {
                backoff
                    .lock()
                    .expect("station backoff lock")
                    .clear_node(&node.name);
                report.skipped_converged.push(node.name);
                continue;
            }
            // The host runs the active Station; the Technician restarts each busy or unprobed
            // Conn Server on its own idle sweep, never on a converge, so Hub only watches.
            StationRollout::Deferred => {
                backoff
                    .lock()
                    .expect("station backoff lock")
                    .clear_node(&node.name);
                report.deferred.push(node.name);
                merge_retry(&mut report.retry_after, OBSERVE_RETRY_DELAY);
                continue;
            }
            // A live report that cannot show the Station gives a converge nothing to compare;
            // without one the converge below refreshes it, as before.
            StationRollout::Unknown if observed.is_some() => {
                report.skipped_unknown.push(node.name);
                merge_retry(&mut report.retry_after, OBSERVE_RETRY_DELAY);
                continue;
            }
            StationRollout::Unknown
            | StationRollout::Missing
            | StationRollout::Outdated
            | StationRollout::Failed => {}
        }

        if !online {
            report.skipped_offline.push(node.name);
            continue;
        }

        if node
            .roles
            .iter()
            .any(|r| matches!(r.status.as_str(), "pending" | "removing"))
        {
            report.skipped_busy.push(node.name);
            merge_retry(&mut report.retry_after, BUSY_RETRY_DELAY);
            continue;
        }

        let prev_op_id = {
            let mut guard = backoff.lock().expect("station backoff lock");
            guard.reset_if_target_changed(&node.name, &target_digest);
            guard.last_op_id(&node.name)
        };

        if let Some(op_id) = prev_op_id {
            match db::get_operation(op_id).await {
                Ok(Some(op)) if op.status.is_open() => {
                    report.skipped_busy.push(node.name);
                    merge_retry(&mut report.retry_after, BUSY_RETRY_DELAY);
                    continue;
                }
                Ok(Some(op)) => {
                    // Operation finished, yet the node is still missing, outdated or failed
                    // against `target_digest` (the converge or an Instance restart failed, or an
                    // older pre-PR-#363 agent succeeded while ignoring `params.station`). Apply
                    // exponential backoff so Hub never spin-loops converging the node.
                    if op.status == Status::Succeeded {
                        tracing::debug!(
                            node = %node.name,
                            operation_id = %op.id,
                            commit = %identity.commit,
                            station = station.as_str(),
                            "station converge succeeded without making the node's Station current; applying backoff"
                        );
                    }
                    let delay = backoff
                        .lock()
                        .expect("station backoff lock")
                        .record_failure(&node.name, &target_digest, current_time(fixed_now));
                    report.skipped_backoff.push(node.name);
                    merge_retry(&mut report.retry_after, delay);
                    continue;
                }
                Ok(None) => {
                    let delay = backoff
                        .lock()
                        .expect("station backoff lock")
                        .record_failure(&node.name, &target_digest, current_time(fixed_now));
                    report.skipped_backoff.push(node.name);
                    merge_retry(&mut report.retry_after, delay);
                    continue;
                }
                Err(err) => {
                    report.errors.push(format!(
                        "read previous station converge operation {op_id} for {}: {err}",
                        node.name
                    ));
                    merge_retry(&mut report.retry_after, SOURCE_ERROR_RETRY_DELAY);
                    continue;
                }
            }
        }

        let check_now = current_time(fixed_now);
        if let Some(next_at) = backoff
            .lock()
            .expect("station backoff lock")
            .next_retry_at(&node.name)
            && check_now < next_at
        {
            let wait = (next_at - check_now).to_std().unwrap_or(BUSY_RETRY_DELAY);
            report.skipped_backoff.push(node.name);
            merge_retry(&mut report.retry_after, wait);
            continue;
        }

        if gateway.locks.has_node_claim(&node.name) {
            report.skipped_busy.push(node.name);
            merge_retry(&mut report.retry_after, BUSY_RETRY_DELAY);
            continue;
        }
        match db::has_running_node_operation(&node.name).await {
            Ok(true) => {
                report.skipped_busy.push(node.name);
                merge_retry(&mut report.retry_after, BUSY_RETRY_DELAY);
                continue;
            }
            Ok(false) => {}
            Err(err) => {
                report.errors.push(format!(
                    "check running operations on {} for station rollout: {err}",
                    node.name
                ));
                merge_retry(&mut report.retry_after, SOURCE_ERROR_RETRY_DELAY);
                continue;
            }
        }

        let scope = if runtime.is_some_and(|r| r.needs_converge() || observed.is_none()) {
            vec!["app-dev".to_owned()]
        } else {
            Vec::new()
        };
        match crate::api::transaction(async || {
            crate::api::converge::admit_node(gateway, &node.name, Some(&scope), false).await
        })
        .await
        {
            Ok(admitted) => {
                let op_id = admitted.operation.id;
                backoff
                    .lock()
                    .expect("station backoff lock")
                    .record_admitted(&node.name, &target_digest, op_id);
                admitted.start(gateway);
                report.admitted_operations.push((node.name, op_id));
                // Admission is asynchronous. In webhook mode there may be no
                // other wake to observe the receipt and apply retry backoff.
                merge_retry(&mut report.retry_after, OBSERVE_RETRY_DELAY);
            }
            Err(err) if err.status() == StatusCode::CONFLICT => {
                report.skipped_busy.push(node.name);
                merge_retry(&mut report.retry_after, BUSY_RETRY_DELAY);
            }
            Err(err) => {
                let delay = backoff
                    .lock()
                    .expect("station backoff lock")
                    .record_failure(&node.name, &target_digest, current_time(fixed_now));
                report.errors.push(format!(
                    "admit scoped Station converge for {}: {} ({})",
                    node.name, err.message, err.code
                ));
                merge_retry(&mut report.retry_after, delay);
            }
        }
    }

    report
}

async fn mirror_candidate<F2, F3, Fut2, Fut3>(
    commit: &str,
    download_station: F2,
    publish_station: &mut F3,
) -> Result<Option<PublicationRecord>, String>
where
    F2: FnOnce(String, PathBuf) -> Fut2,
    Fut2: Future<Output = Result<Option<Download>, String>>,
    F3: FnMut(VerifiedStationArchive) -> Fut3,
    Fut3: Future<Output = Result<PublicationRecord, String>>,
{
    let staging = tempfile::Builder::new()
        .prefix("orbit-station-sync-")
        .tempdir()
        .map_err(|err| format!("create private station staging dir: {err}"))?;
    let Some(download) = download_station(commit.to_owned(), staging.path().to_path_buf()).await?
    else {
        return Ok(None);
    };

    let bytes = download
        .file
        .as_file()
        .metadata()
        .map_err(|err| format!("stat downloaded station tarball: {err}"))?
        .len();
    let identity = StationIdentity {
        commit: commit.to_owned(),
        sha256: download.sha256.clone(),
        bytes,
    };
    identity
        .validate()
        .map_err(|err| format!("downloaded station identity invalid: {err}"))?;

    let archive_path = download.file.path().to_path_buf();
    tokio::task::spawn_blocking(move || verify_station_archive(&archive_path))
        .await
        .map_err(|err| format!("station archive verify task panicked: {err}"))??;

    let filename = Binary::Station(Platform::LinuxX86_64).asset(commit);
    let record = publish_station(VerifiedStationArchive {
        commit: commit.to_owned(),
        filename,
        path: download.file.path().to_path_buf(),
        sha256: download.sha256.clone(),
        bytes,
    })
    .await?;

    Ok(Some(record))
}

fn merge_retry(slot: &mut Option<Duration>, candidate: Duration) {
    *slot = Some(match *slot {
        Some(existing) => existing.min(candidate),
        None => candidate,
    });
}

async fn record_sync_audit(
    commit: &str,
    status: &'static str,
    error_code: Option<&str>,
    message: Option<&str>,
    properties: Value,
) {
    if let Err(err) = db::activities::insert(&NewActivity {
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
        target_node: None,
        target_type: Some("linux_station_release".into()),
        target_id: Some(commit.to_owned()),
        operation_id: None,
        duration_ms: 0,
        properties,
        created_at: Utc::now(),
    })
    .await
    {
        tracing::debug!(%err, "failed to record linux station sync audit activity");
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::io::Write as _;
    use std::sync::{Arc, Mutex as StdMutex};

    use chrono::{TimeDelta, Utc};
    use flate2::Compression as GzCompression;
    use flate2::write::GzEncoder;
    use laravel::Application;
    use orbit_gateway_core::db;
    use orbit_gateway_core::release_storage::{
        ArtifactKey,
        config::{self, NewPublication},
    };
    use orbit_proto::action;
    use orbit_proto::state::{NodeState, RoleState};
    use orbit_proto::station::{
        InstanceStation, InstanceStationState, StationInstall, StationObservation,
    };
    use serde_json::json;
    use sha2::{Digest as _, Sha256};

    use super::*;
    use crate::api::tests::{finished, state as test_state};

    fn commit_sha(byte: u8) -> String {
        format!("{byte:02x}").repeat(20)
    }

    fn build_tarball(
        dir: &Path,
        add: impl FnOnce(&mut tar::Builder<GzEncoder<fs::File>>),
    ) -> Download {
        let file = tempfile::NamedTempFile::new_in(dir).expect("temp tarball");
        {
            let gz = GzEncoder::new(file.reopen().expect("reopen"), GzCompression::fast());
            let mut builder = tar::Builder::new(gz);
            add(&mut builder);
            builder.into_inner().unwrap().finish().unwrap();
        }
        let mut sha = Sha256::new();
        io::copy(&mut file.reopen().expect("reopen for sha"), &mut sha).expect("hash");
        let sha256 = format!("{:x}", sha.finalize());
        Download { file, sha256 }
    }

    fn append_file(
        builder: &mut tar::Builder<GzEncoder<fs::File>>,
        path: &str,
        mode: u32,
        body: &[u8],
    ) {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_size(body.len() as u64);
        header.set_mode(mode);
        builder.append_data(&mut header, path, body).unwrap();
    }

    fn valid_station_download(dir: &Path) -> Download {
        let top = "conn-server-0.8.0-linux-x64";
        build_tarball(dir, |b| {
            append_file(
                b,
                &format!("{top}/conn-server"),
                0o755,
                b"#!/bin/sh\necho conn-server 0.8.0\n",
            );
            append_file(b, &format!("{top}/chrome.json"), 0o644, b"{}");
            append_file(
                b,
                &format!("{top}/sdk-host/index.mjs"),
                0o644,
                b"export const ok = true;\n",
            );
            append_file(
                b,
                &format!("{top}/sdk-host/drivers/claude.mjs"),
                0o644,
                b"export default {};\n",
            );
            append_file(
                b,
                &format!("{top}/sdk-host/node_modules/@anthropic-ai/claude-agent-sdk/package.json"),
                0o644,
                b"{\"name\":\"@anthropic-ai/claude-agent-sdk\",\"version\":\"0.1.0\"}",
            );
        })
    }

    async fn seed_s3_storage_config(endpoint: &str) {
        let access = db::encrypt("station-test-access-key".to_owned())
            .await
            .expect("encrypt access");
        let secret = db::encrypt("station-test-secret-key".to_owned())
            .await
            .expect("encrypt secret");
        db::sql(
            "INSERT INTO release_artifact_storage
                (id, endpoint, region, bucket, access_key_id, secret_access_key_ciphertext,
                 max_releases_per_artifact, updated_at, updated_by_node)
             VALUES (1, ?1, 'nl-ams1', 'orbit-releases', ?2, ?3, 5, '2026-12-17T10:00:00Z', NULL)",
        )
        .expect("prepare storage insert")
        .bind(endpoint)
        .bind(access)
        .bind(secret)
        .update()
        .await
        .expect("insert release_artifact_storage");
    }

    async fn insert_node_with_roles(name: &str, platform: &str, roles: &[(&str, &str)]) {
        db::insert_node(name, "10.0.0.5", &[], Utc::now())
            .await
            .expect("insert node");
        if platform != "linux" {
            db::sql("UPDATE nodes SET platform = ?1 WHERE name = ?2")
                .expect("sql")
                .bind(platform)
                .bind(name)
                .update()
                .await
                .expect("update platform");
        }
        for (role, status) in roles {
            db::set_role(name, role, status, Utc::now())
                .await
                .expect("set role");
        }
    }

    fn record_node_state(
        state: &crate::api::tests::TestState,
        node: &str,
        station_digest: Option<String>,
        now: DateTime<Utc>,
    ) {
        record_node_observation(state, node, station_digest, None, now);
    }

    fn record_node_observation(
        state: &crate::api::tests::TestState,
        node: &str,
        station_digest: Option<String>,
        station_observation: Option<StationObservation>,
        now: DateTime<Utc>,
    ) {
        state.node_states.record(
            NodeState {
                apt_auto_upgrades_disabled: None,
                fleet_root_ca_sha256: None,
                reboot_required: false,
                kernel: None,
                time: None,
                dns: None,
                wireguard_peer: None,
                wireguard: None,
                broker: None,
                dns_resolution: None,
                instance_power: Default::default(),
                remote_control: None,
                vm_observations: Default::default(),
                vm_templates: Vec::new(),
                lan_addresses: Vec::new(),
                agent: None,
                boot_id: None,
                seq: 0,
                extra_capabilities: Vec::new(),
                apple_signing_team_id: None,
                apple_signing_targets: Vec::new(),
                app_install_targets: Vec::new(),
                ios_delivery_targets: Default::default(),
                node: node.into(),
                observed_at: now,
                tool_names: BTreeMap::new(),
                tool_updates: BTreeMap::new(),
                tool_updates_checked_at: None,
                roles: BTreeMap::from([(
                    "app-dev".into(),
                    RoleState {
                        planned: "p".into(),
                        applied: Some("p".into()),
                        drift: vec![],
                    },
                )]),
                tools: BTreeMap::new(),
                settings: "s".into(),
                role_settings: Some(orbit_proto::RoleSettings::default().digest()),
                pki: None,
                runtimes: None,
                station: station_digest,
                station_observation,
                bridge_address: None,
                apt_repositories: Default::default(),
                firewall: Some(orbit_proto::firewall::FirewallState {
                    mode: orbit_proto::firewall::PolicyMode::Enforce,
                    detected_mode: Some(orbit_proto::firewall::PolicyMode::Enforce),
                    transport_ports: Some(state.firewall_ports.transport()),
                    in_sync: Some(true),
                    wireguard_listen_port: None,
                }),
                reserved: BTreeMap::new(),
            },
            now,
        );
    }

    #[test]
    fn verify_station_archive_accepts_valid_and_rejects_malformed_archives() {
        let dir = tempfile::tempdir().unwrap();

        // Valid archive passes.
        let good = valid_station_download(dir.path());
        assert_eq!(verify_station_archive(good.file.path()), Ok(()));

        // Symlink inside archive is rejected.
        let symlink_dl = build_tarball(dir.path(), |b| {
            append_file(b, "top/conn-server", 0o755, b"bin");
            append_file(b, "top/chrome.json", 0o644, b"{}");
            append_file(b, "top/sdk-host/index.mjs", 0o644, b"ok");
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(tar::EntryType::Symlink);
            h.set_size(0);
            h.set_mode(0o777);
            b.append_link(&mut h, "top/evil", "/etc/passwd").unwrap();
        });
        assert!(
            verify_station_archive(symlink_dl.file.path())
                .unwrap_err()
                .contains("forbidden link")
        );

        // Hard link is rejected.
        let hardlink_dl = build_tarball(dir.path(), |b| {
            append_file(b, "top/conn-server", 0o755, b"bin");
            append_file(b, "top/chrome.json", 0o644, b"{}");
            append_file(b, "top/sdk-host/index.mjs", 0o644, b"ok");
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(tar::EntryType::Link);
            h.set_size(0);
            h.set_mode(0o644);
            b.append_link(&mut h, "top/hl", "top/chrome.json").unwrap();
        });
        assert!(
            verify_station_archive(hardlink_dl.file.path())
                .unwrap_err()
                .contains("forbidden link")
        );

        // Path traversal is rejected.
        let traversal_dl = build_tarball(dir.path(), |b| {
            let mut header = tar::Header::new_old();
            header.as_old_mut().name[..15].copy_from_slice(b"../escaped-file");
            header.set_size(1);
            header.set_mode(0o644);
            header.set_entry_type(tar::EntryType::Regular);
            header.set_cksum();
            b.append(&header, &b"x"[..]).unwrap();
        });
        assert!(
            verify_station_archive(traversal_dl.file.path())
                .unwrap_err()
                .contains("traversal")
        );

        // Multiple top-level dirs rejected.
        let multi_dl = build_tarball(dir.path(), |b| {
            append_file(b, "dir-a/conn-server", 0o755, b"bin");
            append_file(b, "dir-b/chrome.json", 0o644, b"{}");
            append_file(b, "dir-a/sdk-host/index.mjs", 0o644, b"ok");
        });
        assert!(
            verify_station_archive(multi_dl.file.path())
                .unwrap_err()
                .contains("multiple top-level")
        );

        // Non-executable conn-server rejected.
        let non_exec_dl = build_tarball(dir.path(), |b| {
            append_file(b, "top/conn-server", 0o644, b"bin");
            append_file(b, "top/chrome.json", 0o644, b"{}");
            append_file(b, "top/sdk-host/index.mjs", 0o644, b"ok");
        });
        assert!(
            verify_station_archive(non_exec_dl.file.path())
                .unwrap_err()
                .contains("executable")
        );

        // Missing sdk-host/index.mjs rejected.
        let missing_sdk = build_tarball(dir.path(), |b| {
            append_file(b, "top/conn-server", 0o755, b"bin");
            append_file(b, "top/chrome.json", 0o644, b"{}");
        });
        assert!(
            verify_station_archive(missing_sdk.file.path())
                .unwrap_err()
                .contains("sdk-host/index.mjs")
        );

        // Missing sdk-host/drivers/claude.mjs rejected (parity with agent REQUIRED_FILES).
        let missing_claude = build_tarball(dir.path(), |b| {
            append_file(b, "top/conn-server", 0o755, b"bin");
            append_file(b, "top/chrome.json", 0o644, b"{}");
            append_file(b, "top/sdk-host/index.mjs", 0o644, b"ok");
            append_file(
                b,
                "top/sdk-host/node_modules/@anthropic-ai/claude-agent-sdk/package.json",
                0o644,
                b"{}",
            );
        });
        assert!(
            verify_station_archive(missing_claude.file.path())
                .unwrap_err()
                .contains("sdk-host/drivers/claude.mjs")
        );

        // Missing claude-agent-sdk package.json rejected.
        let missing_pkg = build_tarball(dir.path(), |b| {
            append_file(b, "top/conn-server", 0o755, b"bin");
            append_file(b, "top/chrome.json", 0o644, b"{}");
            append_file(b, "top/sdk-host/index.mjs", 0o644, b"ok");
            append_file(b, "top/sdk-host/drivers/claude.mjs", 0o644, b"ok");
        });
        assert!(
            verify_station_archive(missing_pkg.file.path())
                .unwrap_err()
                .contains("claude-agent-sdk/package.json")
        );

        // Decompression bomb exceeding bounded decompressed limit is rejected.
        let bomb_dl = build_tarball(dir.path(), |b| {
            append_file(b, "top/conn-server", 0o755, &vec![b'A'; 4096]);
            append_file(b, "top/chrome.json", 0o644, b"{}");
            append_file(b, "top/sdk-host/index.mjs", 0o644, b"ok");
            append_file(b, "top/sdk-host/drivers/claude.mjs", 0o644, b"ok");
            append_file(
                b,
                "top/sdk-host/node_modules/@anthropic-ai/claude-agent-sdk/package.json",
                0o644,
                b"{}",
            );
        });
        assert!(
            verify_station_archive_with_limit(bomb_dl.file.path(), 2048)
                .unwrap_err()
                .contains("exceeds")
        );

        // Corrupt non-gzip bytes rejected.
        let mut bad_gz = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
        bad_gz.write_all(b"not-a-gzip-archive").unwrap();
        assert!(verify_station_archive(bad_gz.path()).is_err());
    }

    fn with_station_agent() -> Application {
        crate::app::testing_with(|state| {
            let agent = crate::bus::fake::Agent::new(|kind, params| match kind {
                action::NODE_CONVERGE => {
                    let station_digest = params
                        .get("station")
                        .and_then(|v| serde_json::from_value::<StationPin>(v.clone()).ok())
                        .map(|pin| pin.identity.digest());
                    Ok(json!({
                        "roles": {"app-dev": {"status": "converged"}},
                        "state": {
                            "node": "dev-drifted",
                            "observed_at": Utc::now(),
                            "roles": {"app-dev": {"planned": "p", "applied": "p", "drift": []}},
                            "tools": {},
                            "settings": "s",
                            "role_settings": orbit_proto::RoleSettings::default().digest(),
                            "station": station_digest,
                        }
                    }))
                }
                action::ROUTE_CADDY_CONVERGE => Ok(json!({"applied": true})),
                other => panic!("unexpected action {other}"),
            });
            state.bus = Arc::new(
                crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
            );
        })
    }

    fn with_failing_station_agent() -> Application {
        crate::app::testing_with(|state| {
            let agent = crate::bus::fake::Agent::new(|kind, _| match kind {
                action::NODE_CONVERGE => Ok(json!({
                    "roles": {
                        "app-dev": {
                            "status": "failed",
                            "error_code": "station.download_failed",
                            "error": "simulated station fetch error",
                        }
                    }
                })),
                other => panic!("unexpected action {other}"),
            });
            state.bus = Arc::new(
                crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
            );
        })
    }

    #[laravel::test(app = with_station_agent)]
    async fn reconcile_mirrors_verifies_triggers_scoped_app_dev_and_never_persists_presigned_url(
        app: Application,
    ) {
        let state = test_state(&app).await;
        let agent = state.bus.agent().expect("fake agent");
        let now = Utc::now();
        let commit = commit_sha(0x9a);

        // Unconfigured S3: mint_active_station_pin reports the named unavailable outcome.
        assert_eq!(
            mint_active_station_pin_at(now, async |_| Ok(true)).await,
            Err(StationPinError::StorageUnconfigured)
        );

        // Configure S3 with a public UpCloud HTTPS endpoint (presign_get_at is pure local SigV4).
        seed_s3_storage_config("https://s3.nl-ams1.upcloudobjects.com").await;

        // Seed nodes covering every eligibility/skip case:
        // 1. dev-drifted: online Linux app-dev without Station -> MUST be converged!
        // 2. dev-converged: online Linux app-dev already matching target digest -> MUST be skipped!
        // 3. dev-offline: offline Linux app-dev -> MUST be skipped!
        // 4. dev-busy: online Linux app-dev with active node lock -> MUST be skipped!
        // 5. prod-only: online Linux app-prod (no app-dev) -> MUST be ignored!
        // 6. mac-dev: online macOS node -> MUST be ignored!
        insert_node_with_roles("dev-drifted", "linux", &[("app-dev", "active")]).await;
        insert_node_with_roles("dev-converged", "linux", &[("app-dev", "active")]).await;
        insert_node_with_roles("dev-offline", "linux", &[("app-dev", "active")]).await;
        insert_node_with_roles("dev-busy", "linux", &[("app-dev", "active")]).await;
        insert_node_with_roles("prod-only", "linux", &[("app-prod", "active")]).await;
        insert_node_with_roles("mac-dev", "macos", &[("app-dev", "active")]).await;

        for online_node in [
            "dev-drifted",
            "dev-converged",
            "dev-busy",
            "prod-only",
            "mac-dev",
        ] {
            db::record_seal_key(online_node, &agent.seal_key(online_node))
                .await
                .unwrap();
            crate::presence::test_seen(online_node, "0.1.0", now)
                .await
                .unwrap();
        }
        // Hold node lock on dev-busy so rollout skips it cleanly.
        let _busy_claim = state
            .locks
            .try_claim_all(ResourceKind::Node, &["dev-busy".to_owned()])
            .expect("claim dev-busy");

        // Pre-compute the exact tarball identity so dev-converged can report it up front.
        let preview_dir = tempfile::tempdir().unwrap();
        let preview_dl = valid_station_download(preview_dir.path());
        let expected_bytes = preview_dl.file.as_file().metadata().unwrap().len();
        let expected_sha256 = preview_dl.sha256.clone();
        let expected_identity = StationIdentity {
            commit: commit.clone(),
            sha256: expected_sha256.clone(),
            bytes: expected_bytes,
        };
        let expected_digest = expected_identity.digest();
        promote_station(&commit, &expected_sha256).await;

        record_node_state(&state, "dev-drifted", None, now);
        record_node_state(&state, "dev-converged", Some(expected_digest.clone()), now);
        record_node_state(&state, "dev-busy", None, now);
        record_node_state(&state, "dev-offline", None, now);

        // Capture every tracing log line emitted during mirror + converge to prove zero signature leaks.
        let captured_logs = Arc::new(StdMutex::new(Vec::<u8>::new()));
        struct SharedBuf(Arc<StdMutex<Vec<u8>>>);
        impl io::Write for SharedBuf {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let log_writer = Arc::clone(&captured_logs);
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .with_ansi(false)
            .with_writer(move || SharedBuf(Arc::clone(&log_writer)))
            .finish();
        let _log_guard = tracing::subscriber::set_default(subscriber);

        let backoff = Mutex::new(RolloutBackoff::default());
        let commit_for_dl = commit.clone();
        let report = reconcile_with(
            &state,
            &backoff,
            Some(now),
            async |prev| {
                assert_eq!(prev, None);
                Ok(Some(commit_for_dl.clone()))
            },
            async |requested_commit, staging_dir| {
                assert_eq!(requested_commit, commit_for_dl);
                Ok(Some(valid_station_download(&staging_dir)))
            },
            |verified| async move {
                let paths = ArtifactKey::linux_station()
                    .object_paths(&verified.commit, &verified.filename)
                    .expect("paths");
                config::record_publication(&NewPublication {
                    artifact_key: &ArtifactKey::linux_station().as_str(),
                    revision: &verified.commit,
                    s3_prefix: &paths.prefix,
                    archive_filename: &verified.filename,
                    archive_sha256: &verified.sha256,
                    archive_bytes: verified.bytes,
                    signing_operation_id: None,
                    published_at: now,
                })
                .await
                .map_err(|e| e.to_string())
            },
            async |_| Ok(()),
            async |_| Ok(true),
        )
        .await;

        assert!(report.errors.is_empty(), "errors: {:?}", report.errors);
        assert_eq!(report.mirrored_commit.as_deref(), Some(commit.as_str()));
        assert_eq!(report.active_commit.as_deref(), Some(commit.as_str()));
        assert_eq!(report.admitted_operations.len(), 1);
        assert_eq!(report.admitted_operations[0].0, "dev-drifted");
        assert_eq!(report.skipped_converged, vec!["dev-converged"]);
        assert_eq!(report.skipped_busy, vec!["dev-busy"]);
        assert_eq!(report.skipped_offline, vec!["dev-offline"]);
        assert!(report.retry_after.is_some());

        // Wait for the scoped `app-dev` converge operation on `dev-drifted` to finish.
        let op_id = report.admitted_operations[0].1;
        let done = finished(&state, &op_id.to_string()).await;
        assert_eq!(done["status"], "succeeded", "{done}");

        // Verify the agent received a valid `node.converge` with `roles: ["app-dev"]`, `full: false`,
        // and a freshly minted 35-minute SigV4 presigned `station` pin!
        let runs = agent.runs();
        let converge_runs: Vec<_> = runs
            .iter()
            .filter(|r| r.kind == action::NODE_CONVERGE)
            .collect();
        assert_eq!(converge_runs.len(), 1, "{runs:?}");
        assert_eq!(converge_runs[0].node, "dev-drifted");
        assert_eq!(converge_runs[0].params["roles"], json!(["app-dev"]));
        assert_eq!(converge_runs[0].params["full"], json!(false));

        let sent_pin: StationPin =
            serde_json::from_value(converge_runs[0].params["station"].clone())
                .expect("station pin");
        assert_eq!(sent_pin.validate(), Ok(()));
        assert_eq!(sent_pin.identity, expected_identity);
        assert!(
            sent_pin.url.starts_with(&format!(
                "https://s3.nl-ams1.upcloudobjects.com/orbit-releases/linux/station/{commit}/orbit-station-{commit}-linux-x86_64.tar.gz?"
            )),
            "unexpected url: {}",
            sent_pin.url
        );
        assert!(sent_pin.url.contains("X-Amz-Expires=2100"));
        assert!(sent_pin.url.contains("X-Amz-Signature="));

        // CRITICAL SECURITY CHECK: the presigned S3 URL / X-Amz-Signature MUST NEVER be persisted
        // in `operations`, `operation_steps`, `activities`, or emitted in tracing logs!
        let op_row = db::get_operation(op_id).await.unwrap().unwrap();
        assert_eq!(op_row.input, json!({"roles": ["app-dev"], "full": false}));
        let serialized_op = serde_json::to_string(&op_row).unwrap();
        assert!(!serialized_op.contains("X-Amz-Signature"));
        assert!(!serialized_op.contains("X-Amz-Credential"));

        let step_rows = db::sql("SELECT result FROM operation_steps")
            .unwrap()
            .select()
            .await
            .unwrap();
        for row in step_rows {
            let payload: String = row.try_get(0).unwrap();
            assert!(!payload.contains("X-Amz-Signature"), "{payload}");
            assert!(!payload.contains("X-Amz-Credential"), "{payload}");
        }

        let activity_rows = db::sql("SELECT message, properties FROM activities")
            .unwrap()
            .select()
            .await
            .unwrap();
        for row in activity_rows {
            for col in [0usize, 1usize] {
                if let Ok(Some(text)) = row.try_get::<Option<String>>(col) {
                    assert!(!text.contains("X-Amz-Signature"), "{text}");
                    assert!(!text.contains("X-Amz-Credential"), "{text}");
                }
            }
        }

        let logs = String::from_utf8_lossy(&captured_logs.lock().unwrap()).into_owned();
        assert!(
            !logs.contains("X-Amz-Signature"),
            "signature leaked in logs: {logs}"
        );
        assert!(
            !logs.contains("X-Amz-Credential"),
            "credential leaked in logs: {logs}"
        );
    }

    #[laravel::test(app = with_failing_station_agent)]
    async fn rollout_applies_exponential_backoff_after_failed_converge_and_resets_on_new_commit(
        app: Application,
    ) {
        let state = test_state(&app).await;
        let agent = state.bus.agent().expect("fake agent");
        let now = Utc::now();
        let commit_a = commit_sha(0xaa);
        let commit_b = commit_sha(0xbb);

        seed_s3_storage_config("https://s3.nl-ams1.upcloudobjects.com").await;
        insert_node_with_roles("dev-fail", "linux", &[("app-dev", "active")]).await;
        db::record_seal_key("dev-fail", &agent.seal_key("dev-fail"))
            .await
            .unwrap();
        crate::presence::test_seen("dev-fail", "0.1.0", now)
            .await
            .unwrap();
        record_node_state(&state, "dev-fail", None, now);

        // Seed active publication for commit_a, the promoted Linux Station.
        promote_station(&commit_a, &"1".repeat(64)).await;
        let filename_a = Binary::Station(Platform::LinuxX86_64).asset(&commit_a);
        let paths_a = ArtifactKey::linux_station()
            .object_paths(&commit_a, &filename_a)
            .unwrap();
        config::record_publication(&NewPublication {
            artifact_key: &ArtifactKey::linux_station().as_str(),
            revision: &commit_a,
            s3_prefix: &paths_a.prefix,
            archive_filename: &filename_a,
            archive_sha256: &"1".repeat(64),
            archive_bytes: 2048,
            signing_operation_id: None,
            published_at: now,
        })
        .await
        .unwrap();

        let backoff = Mutex::new(RolloutBackoff::default());
        // Pass 1: admits converge for dev-fail (which will fail because no seal key is recorded).
        let r1 = reconcile_with(
            &state,
            &backoff,
            Some(now),
            async |_| Ok(None),
            async |_, _| unreachable!(),
            |_| async { unreachable!() },
            async |_| Ok(()),
            async |_| Ok(true),
        )
        .await;
        assert_eq!(r1.admitted_operations.len(), 1);
        let op1 = r1.admitted_operations[0].1;
        let done = finished(&state, &op1.to_string()).await;
        assert_eq!(done["status"], "failed", "{done}");

        // Pass 2 immediately after failure: transitions into 60s backoff and does NOT re-admit.
        let r2 = reconcile_with(
            &state,
            &backoff,
            Some(now + TimeDelta::seconds(5)),
            async |_| Ok(None),
            async |_, _| unreachable!(),
            |_| async { unreachable!() },
            async |_| Ok(()),
            async |_| Ok(true),
        )
        .await;
        assert!(r2.admitted_operations.is_empty());
        assert_eq!(r2.skipped_backoff, vec!["dev-fail"]);
        assert_eq!(r2.retry_after, Some(BACKOFF_INITIAL));

        // Pass 3 while still inside backoff window: still skipped.
        let r3 = reconcile_with(
            &state,
            &backoff,
            Some(now + TimeDelta::seconds(30)),
            async |_| Ok(None),
            async |_, _| unreachable!(),
            |_| async { unreachable!() },
            async |_| Ok(()),
            async |_| Ok(true),
        )
        .await;
        assert!(r3.admitted_operations.is_empty());
        assert_eq!(r3.skipped_backoff, vec!["dev-fail"]);

        // Pass 4 when a brand new promoted commit_b arrives: backoff resets immediately and admits!
        promote_station(&commit_b, &"2".repeat(64)).await;
        let filename_b = Binary::Station(Platform::LinuxX86_64).asset(&commit_b);
        let paths_b = ArtifactKey::linux_station()
            .object_paths(&commit_b, &filename_b)
            .unwrap();
        config::record_publication(&NewPublication {
            artifact_key: &ArtifactKey::linux_station().as_str(),
            revision: &commit_b,
            s3_prefix: &paths_b.prefix,
            archive_filename: &filename_b,
            archive_sha256: &"2".repeat(64),
            archive_bytes: 4096,
            signing_operation_id: None,
            published_at: now + TimeDelta::seconds(35),
        })
        .await
        .unwrap();
        let r4 = reconcile_with(
            &state,
            &backoff,
            Some(now + TimeDelta::seconds(35)),
            async |_| Ok(None),
            async |_, _| unreachable!(),
            |_| async { unreachable!() },
            async |_| Ok(()),
            async |_| Ok(true),
        )
        .await;
        assert_eq!(r4.admitted_operations.len(), 1);
        let _ = finished(&state, &r4.admitted_operations[0].1.to_string()).await;
    }

    fn observation(
        install: StationInstall,
        active: &str,
        instances: &[(u64, InstanceStationState, &str)],
    ) -> StationObservation {
        StationObservation {
            host: None,
            host_absent: false,
            provider_cli_pending: false,
            install,
            active: Some(active.to_owned()),
            instances: instances
                .iter()
                .map(|(id, state, target)| {
                    (
                        *id,
                        InstanceStation {
                            state: *state,
                            target: Some((*target).to_owned()),
                        },
                    )
                })
                .collect(),
        }
    }

    /// Runs one rollout pass at `at` against the already active publication, with no discovery.
    async fn rollout_pass(
        state: &crate::api::tests::TestState,
        backoff: &Mutex<RolloutBackoff>,
        at: DateTime<Utc>,
    ) -> ReconcileReport {
        reconcile_with(
            state,
            backoff,
            Some(at),
            async |_| Ok(None),
            async |_, _| unreachable!(),
            |_| async { unreachable!() },
            async |_| Ok(()),
            async |_| Ok(true),
        )
        .await
    }

    fn with_standalone_agent() -> Application {
        standalone_agent(true)
    }

    fn with_busy_host() -> Application {
        standalone_agent(false)
    }

    fn standalone_agent(fail_restart: bool) -> Application {
        use std::sync::atomic::{AtomicUsize, Ordering};
        crate::app::testing_builder(move |state| {
            // CONNECT also schedules a firewall order unrelated to Station.
            state.hooks.sync_cluster_lan = None;
            let attempts = AtomicUsize::new(0);
            let agent = crate::bus::fake::Agent::new_with_node(move |node, kind, params| {
                assert_eq!(kind, action::NODE_CONVERGE);
                assert_eq!(node, "solo");
                let mut receipt = json!({"roles":{}});
                let mut service = json!({"active":"old","healthy":true});
                match (attempts.fetch_add(1, Ordering::Relaxed), fail_restart) {
                    (0, _) => {
                        service["pending"] = json!("busy");
                        receipt["host_station_problem"] = json!("conn.host_station_busy");
                    }
                    (1, true) => {
                        service["pending"] = json!("failed");
                        receipt["host_station_error"] = json!("conn.host_station_restart_failed");
                    }
                    (1, false) | (2, true) => {
                        service["active"] = params["station"]["sha256"].clone()
                    }
                    _ => panic!("unexpected standalone restart"),
                }
                receipt["state"] = json!({
                    "node":node,"observed_at":Utc::now(),"roles":{},"tools":{},"settings":"",
                    "station_observation":{"install":"missing","host":service}
                });
                Ok(receipt)
            });
            state.bus = Arc::new(
                crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
            );
        })
        .create()
    }

    #[laravel::test(app = with_busy_host)]
    async fn host_station_rollout_resumes_after_an_unreadable_report_without_a_webhook(
        app: Application,
    ) {
        use crate::presence::{test_come_online, test_node_state_put};

        let state = test_state(&app).await;
        let release = super::super::service().await.unwrap();
        let agent = state.bus.agent().unwrap();
        let now = Utc::now();
        seed_s3_storage_config("https://s3.nl-ams1.upcloudobjects.com").await;
        let pin = seed_station_publication(STATION_FLOOR_COMMIT, 'a', 2048, now).await;
        let target = pin.station_identity().unwrap().sha256;
        insert_node_with_roles("solo", "linux", &[]).await;
        db::set_nats_key("solo", "key-solo").await.unwrap();
        db::record_seal_key("solo", &agent.seal_key("solo"))
            .await
            .unwrap();
        let boot = Uuid::new_v4();
        let put = async |seq: u64, host: Value| {
            let report: NodeState = serde_json::from_value(json!({
                "node":"solo","roles":{},"tools":{},"settings":"","observed_at":Utc::now(),
                "boot_id":boot,"seq":seq,"station_observation":{"install":"missing","host":host}
            }))
            .unwrap();
            assert!(test_node_state_put(&state, report, Utc::now(), false).await);
        };
        let backoff = Mutex::new(RolloutBackoff::default());
        let woke = async || futures::poll!(std::pin::pin!(release.wake.notified())).is_ready();
        let on_wake = async |at| {
            assert!(
                woke().await,
                "webhook mode requires an actual automation wake"
            );
            rollout_pass(&state, &backoff, at).await
        };
        let follow_up = async |previous: &ReconcileReport, at: DateTime<Utc>| {
            let delay = previous
                .retry_after
                .expect("rollout must schedule its own pass");
            let next = at + TimeDelta::from_std(delay).unwrap();
            (rollout_pass(&state, &backoff, next).await, next)
        };

        // CONNECT can beat the first KV put. No other node needs work.
        assert!(test_come_online(&state, "solo", now).await.unwrap());
        assert_eq!(on_wake(now).await.outcome(), ReconcileOutcome::Idle);
        assert!(agent.runs().is_empty());
        put(1, json!({"active":"old","healthy":true})).await;
        let first = on_wake(now).await;
        assert_eq!(first.admitted_operations.len(), 1);
        let busy = finished(&state, &first.admitted_operations[0].1.to_string()).await;
        assert_eq!(
            busy["result"]["nodes"]["solo"]["problems"],
            json!(["conn.host_station_busy"])
        );

        put(2, Value::Null).await;
        let (missing, at) = follow_up(&first, now).await;
        assert_eq!(missing.outcome(), ReconcileOutcome::Idle);
        assert!(missing.admitted_operations.is_empty());
        assert!(!woke().await);
        assert!(
            state
                .node_states
                .reported_station_releases()
                .contains("old")
        );

        // The old release is readable again. Honor the previous busy receipt
        // before retrying, even though its worker already went idle.
        put(3, json!({"active":"old","healthy":true,"pending":"busy"})).await;
        let resumed = on_wake(at).await;
        assert_eq!(resumed.skipped_backoff, ["solo"]);
        assert_eq!(resumed.retry_after, Some(BACKOFF_INITIAL));
        let (retry, at) = follow_up(&resumed, at).await;
        assert_eq!(retry.admitted_operations.len(), 1);
        let done = finished(&state, &retry.admitted_operations[0].1.to_string()).await;
        assert_eq!(done["status"], "succeeded");
        let current = json!({"active":target,"healthy":true});
        put(4, current.clone()).await;
        assert_eq!(on_wake(at).await.outcome(), ReconcileOutcome::Idle);
        let (quiet, _) = follow_up(&retry, at).await;
        assert_eq!(quiet.states["solo"], StationRollout::Current);
        assert_eq!(quiet.outcome(), ReconcileOutcome::Idle);
        put(5, current).await;
        assert!(!woke().await);
        assert_eq!(agent.runs().len(), 2);
    }

    #[laravel::test(app = with_standalone_agent)]
    async fn host_station_rollout_dispatches_only_reported_linux_services_and_retries(
        app: Application,
    ) {
        let state = test_state(&app).await;
        let agent = state.bus.agent().unwrap();
        let now = Utc::now();
        seed_s3_storage_config("https://s3.nl-ams1.upcloudobjects.com").await;
        let publication = seed_station_publication(STATION_FLOOR_COMMIT, 'a', 2048, now).await;
        let identity = publication.station_identity().unwrap();
        let report = |name: &str, active: &str, busy: bool| {
            let mut o = observation(StationInstall::Missing, "unused", &[]);
            o.active = None;
            o.host = Some(orbit_proto::station::HostStationObservation {
                active: Some(active.into()),
                healthy: true,
                pending: busy.then_some(orbit_proto::station::HostStationPending::Busy),
            });
            record_node_observation(&state, name, None, Some(o), now);
        };
        for name in ["solo", "absent", "unknown", "offline", "desktop", "current"] {
            insert_node_with_roles(name, if name == "desktop" { "macos" } else { "linux" }, &[])
                .await;
            if name != "offline" {
                db::record_seal_key(name, &agent.seal_key(name))
                    .await
                    .unwrap();
                crate::presence::test_seen(name, "0.1.0", now)
                    .await
                    .unwrap();
            }
            match name {
                "unknown" => {}
                "absent" => record_node_state(&state, name, None, now),
                "current" => report(name, &identity.sha256, false),
                _ => report(name, "old", true),
            }
        }
        // A single webhook starts the worker. Advance the test clock only by
        // delays requested by the worker, with no external wake after admission.
        let worker = ReconcileCoordinator::new();
        let passes = Mutex::new(Vec::new());
        let at = Mutex::new(now);
        assert!(worker.try_enter());
        worker
            .run_loop(|| async {
                let when = *at.lock().unwrap();
                let pass = rollout_pass(&state, &worker.backoff, when).await;
                let mut receipt = None;
                if let Some((name, id)) = pass.admitted_operations.first() {
                    assert_eq!(name, "solo");
                    assert_eq!(pass.admitted_operations.len(), 1);
                    receipt = Some(finished(&state, &id.to_string()).await);
                }
                let outcome = pass.outcome();
                let mut history = passes.lock().unwrap();
                history.push((pass, receipt));
                assert!(history.len() <= 6, "worker did not settle");
                match outcome {
                    ReconcileOutcome::RetryAfter(delay) => {
                        *at.lock().unwrap() += TimeDelta::from_std(delay).unwrap();
                        ReconcileOutcome::RetryAfter(Duration::ZERO)
                    }
                    ReconcileOutcome::Idle => ReconcileOutcome::Idle,
                }
            })
            .await;
        let passes = passes.into_inner().unwrap();
        let [
            (first, Some(busy)),
            (after, None),
            (retry, Some(failed)),
            (wait, None),
            (recovery, Some(done)),
            (quiet, None),
        ] = passes.as_slice()
        else {
            panic!("expected busy, failed and successful admissions with follow-ups");
        };
        assert_eq!(first.skipped_offline, ["offline"]);
        assert_eq!(first.skipped_converged, ["current"]);
        assert_eq!(first.retry_after, Some(OBSERVE_RETRY_DELAY));
        assert_eq!(busy["status"], "succeeded");
        assert_eq!(
            busy["result"]["nodes"]["solo"]["problems"],
            json!(["conn.host_station_busy"])
        );
        let runs = agent.runs();
        let order = runs
            .iter()
            .find(|r| r.kind == action::NODE_CONVERGE)
            .unwrap();
        assert_eq!(order.params["roles"], json!([]));
        assert_eq!(order.params["host_station"], true);
        assert_eq!(order.params["station"]["sha256"], identity.sha256);
        assert!(order.params.get("instances").is_none());
        assert_eq!(after.skipped_backoff, ["solo"]);
        assert_eq!(after.retry_after, Some(BACKOFF_INITIAL));
        assert_eq!(wait.retry_after, Some(2 * BACKOFF_INITIAL));
        assert_eq!(quiet.retry_after, None);
        assert!(!worker.in_flight.load(Ordering::Acquire));
        assert_eq!(retry.admitted_operations.len(), 1);
        assert_eq!(failed["status"], "failed");
        assert_eq!(
            failed["result"]["nodes"]["solo"]["error_code"],
            "conn.host_station_restart_failed"
        );
        assert_eq!(wait.states["solo"], StationRollout::Failed);
        assert_eq!(wait.skipped_backoff, ["solo"]);
        assert_eq!(recovery.admitted_operations.len(), 1);
        assert_eq!(done["status"], "succeeded");
        assert!(quiet.admitted_operations.is_empty());
        assert_eq!(quiet.states["solo"], StationRollout::Current);
    }

    #[laravel::test(app = with_station_agent)]
    async fn host_station_rollout_mixed_dispatch_uses_one_pin_for_both_consumers(app: Application) {
        let state = test_state(&app).await;
        let agent = state.bus.agent().unwrap();
        let now = Utc::now();
        seed_s3_storage_config("https://s3.nl-ams1.upcloudobjects.com").await;
        let pin = seed_station_publication(STATION_FLOOR_COMMIT, 'a', 2048, now).await;
        let name = "mixed";
        insert_node_with_roles(name, "linux", &[("app-dev", "active")]).await;
        db::record_seal_key(name, &agent.seal_key(name))
            .await
            .unwrap();
        crate::presence::test_seen(name, "0.1.0", now)
            .await
            .unwrap();
        for (host, runtime) in [(true, true), (false, true), (true, false)] {
            let release = &pin.archive_sha256;
            let mut observed = observation(StationInstall::Current, release, &[]);
            observed.host = Some(orbit_proto::station::HostStationObservation {
                active: Some(if host { "old".into() } else { release.clone() }),
                healthy: true,
                pending: host.then_some(orbit_proto::station::HostStationPending::Busy),
            });
            let digest = (!runtime).then(|| pin.station_identity().unwrap().digest());
            record_node_observation(&state, name, digest, Some(observed), now);
            let pass = rollout_pass(&state, &Mutex::new(RolloutBackoff::default()), now).await;
            assert_eq!(pass.admitted_operations.len(), 1);
            let done = finished(&state, &pass.admitted_operations[0].1.to_string()).await;
            assert_eq!(done["status"], "succeeded");
            let runs = agent.runs();
            let order = runs
                .iter()
                .rev()
                .find(|r| r.kind == action::NODE_CONVERGE)
                .unwrap();
            assert_eq!(order.params.get("instances").is_some(), runtime);
            assert_eq!(order.params["host_station"] == true, host);
            assert_eq!(order.params["station"]["sha256"], *release);
        }
    }

    #[laravel::test(app = crate::app::testing)]
    async fn rollout_separates_station_states_and_never_completes_while_instances_are_deferred(
        app: Application,
    ) {
        use orbit_gateway_core::converge::StationRollout as R;

        let state = test_state(&app).await;
        let now = Utc::now();
        let commit = commit_sha(0xa1);
        seed_s3_storage_config("https://s3.nl-ams1.upcloudobjects.com").await;
        let active = seed_station_publication(&commit, '1', 2048, now).await;
        let target = active.station_identity().unwrap().digest();
        let release = active.archive_sha256.clone();
        let older = "9".repeat(64);
        let older_digest = StationIdentity {
            commit: commit_sha(0xb2),
            sha256: older.clone(),
            bytes: 2048,
        }
        .digest();

        let nodes = [
            "dev-current",
            "dev-legacy",
            "dev-quiet",
            "dev-deferred",
            "dev-probe",
            "dev-unavailable",
            "dev-missing",
            "dev-outdated",
            "dev-mismatched",
            "dev-failed",
            "dev-offline",
        ];
        for node in nodes {
            // Mark the four converge-needing nodes pending so rollout_pass classifies their state
            // without admitting converge operations in this classification pass.
            let status = if matches!(
                node,
                "dev-missing" | "dev-outdated" | "dev-mismatched" | "dev-failed"
            ) {
                "pending"
            } else {
                "active"
            };
            insert_node_with_roles(node, "linux", &[("app-dev", status)]).await;
        }
        // Every node except dev-offline is online.
        for node in nodes.into_iter().filter(|n| *n != "dev-offline") {
            crate::presence::test_seen(node, "0.1.0", now)
                .await
                .unwrap();
        }
        let current = |instances: &[(u64, InstanceStationState, &str)]| {
            Some(observation(StationInstall::Current, &release, instances))
        };
        record_node_observation(
            &state,
            "dev-current",
            Some(target.clone()),
            current(&[(1, InstanceStationState::Current, &release)]),
            now,
        );
        // An older Technician: no observation, judged by its verified digest alone.
        record_node_state(&state, "dev-legacy", Some(target.clone()), now);
        // An online quiet node whose last report is >75 s old still counts as current.
        record_node_observation(
            &state,
            "dev-quiet",
            Some(target.clone()),
            current(&[]),
            now - TimeDelta::minutes(10),
        );
        // Mixed: the host digest matches, one Instance is current and another still busy.
        record_node_observation(
            &state,
            "dev-deferred",
            Some(target.clone()),
            current(&[
                (1, InstanceStationState::Current, &release),
                (2, InstanceStationState::DeferredBusy, &release),
            ]),
            now,
        );
        record_node_observation(
            &state,
            "dev-probe",
            Some(target.clone()),
            current(&[(3, InstanceStationState::DeferredProbeFailed, &release)]),
            now,
        );
        record_node_observation(
            &state,
            "dev-unavailable",
            Some(target.clone()),
            Some(observation(StationInstall::Unavailable, &release, &[])),
            now,
        );
        record_node_observation(
            &state,
            "dev-missing",
            None,
            Some(StationObservation {
                host: None,
                host_absent: false,
                provider_cli_pending: false,
                install: StationInstall::Missing,
                active: None,
                instances: BTreeMap::new(),
            }),
            now,
        );
        // Desired/actual mismatch: the node verified and runs an older Station.
        record_node_observation(
            &state,
            "dev-outdated",
            Some(older_digest),
            Some(observation(StationInstall::Current, &older, &[])),
            now,
        );
        // The verified digest matches, but the host actually runs another release.
        record_node_observation(
            &state,
            "dev-mismatched",
            Some(target.clone()),
            Some(observation(StationInstall::Mismatched, &older, &[])),
            now,
        );
        // The idle restart onto the active Station failed.
        record_node_observation(
            &state,
            "dev-failed",
            Some(target.clone()),
            current(&[(4, InstanceStationState::Failed, &release)]),
            now,
        );
        // An offline node's cached matching digest is not trusted as live: Unknown + skipped_offline.
        record_node_observation(
            &state,
            "dev-offline",
            Some(target.clone()),
            current(&[]),
            now,
        );

        let backoff = Mutex::new(RolloutBackoff::default());
        let r1 = rollout_pass(&state, &backoff, now).await;
        assert!(r1.errors.is_empty(), "{:?}", r1.errors);
        assert!(r1.admitted_operations.is_empty());
        let expected = BTreeMap::from([
            ("dev-current".to_owned(), R::Current),
            ("dev-legacy".to_owned(), R::Current),
            ("dev-quiet".to_owned(), R::Current),
            ("dev-deferred".to_owned(), R::Deferred),
            ("dev-probe".to_owned(), R::Deferred),
            ("dev-unavailable".to_owned(), R::Unknown),
            ("dev-missing".to_owned(), R::Missing),
            ("dev-outdated".to_owned(), R::Outdated),
            ("dev-mismatched".to_owned(), R::Outdated),
            ("dev-failed".to_owned(), R::Failed),
            ("dev-offline".to_owned(), R::Unknown),
        ]);
        assert_eq!(r1.states, expected);
        // Nodes are visited in name order.
        assert_eq!(
            r1.skipped_converged,
            vec!["dev-current", "dev-legacy", "dev-quiet"]
        );
        assert_eq!(r1.deferred, vec!["dev-deferred", "dev-probe"]);
        assert_eq!(r1.skipped_unknown, vec!["dev-unavailable"]);
        assert_eq!(
            r1.skipped_busy,
            vec![
                "dev-failed",
                "dev-mismatched",
                "dev-missing",
                "dev-outdated"
            ]
        );
        assert_eq!(r1.skipped_offline, vec!["dev-offline"]);
        assert_eq!(r1.retry_after, Some(BUSY_RETRY_DELAY));
        assert!(!r1.complete());

        // Bring dev-offline online and settle every non-deferred node.
        crate::presence::test_seen("dev-offline", "0.1.0", now)
            .await
            .unwrap();
        for node in [
            "dev-unavailable",
            "dev-missing",
            "dev-outdated",
            "dev-mismatched",
            "dev-failed",
            "dev-offline",
        ] {
            record_node_state(&state, node, Some(target.clone()), now);
        }
        let r2 = rollout_pass(&state, &backoff, now).await;
        assert!(
            r2.states
                .values()
                .all(|s| matches!(s, R::Current | R::Deferred))
        );
        assert_eq!(r2.deferred, vec!["dev-deferred", "dev-probe"]);
        assert!(!r2.complete());

        // Deferred recovery: the Technician's idle sweep restarts both Conn Servers.
        record_node_observation(
            &state,
            "dev-deferred",
            Some(target.clone()),
            current(&[
                (1, InstanceStationState::Current, &release),
                (2, InstanceStationState::Current, &release),
            ]),
            now,
        );
        record_node_observation(&state, "dev-probe", Some(target.clone()), current(&[]), now);
        let r3 = rollout_pass(&state, &backoff, now).await;
        assert!(r3.deferred.is_empty());
        assert_eq!(r3.retry_after, None);
        assert_eq!(r3.skipped_converged.len(), nodes.len());
        assert!(r3.complete());
    }

    /// A Technician whose converge installs the pinned Station but whose idle restart of
    /// Instance 5's Conn Server keeps failing.
    fn with_failed_restart_station_agent() -> Application {
        crate::app::testing_with(|state| {
            let agent = crate::bus::fake::Agent::new(|kind, params| match kind {
                action::NODE_CONVERGE => {
                    let identity = params
                        .get("station")
                        .and_then(|v| serde_json::from_value::<StationPin>(v.clone()).ok())
                        .map(|pin| pin.identity)
                        .expect("station pin");
                    Ok(json!({
                        "roles": {"app-dev": {"status": "converged"}},
                        "state": {
                            "node": "dev-restart",
                            "observed_at": Utc::now(),
                            "roles": {"app-dev": {"planned": "p", "applied": "p", "drift": []}},
                            "tools": {},
                            "settings": "s",
                            "role_settings": orbit_proto::RoleSettings::default().digest(),
                            "station": identity.digest(),
                            "station_observation": {
                                "install": "current",
                                "active": identity.sha256,
                                "instances": {"5": {"state": "failed", "target": identity.sha256}},
                            },
                        }
                    }))
                }
                action::ROUTE_CADDY_CONVERGE => Ok(json!({"applied": true})),
                other => panic!("unexpected action {other}"),
            });
            state.bus = Arc::new(
                crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
            );
        })
    }

    #[laravel::test(app = with_failed_restart_station_agent)]
    async fn rollout_backs_off_a_node_whose_instance_restart_keeps_failing(app: Application) {
        let state = test_state(&app).await;
        let agent = state.bus.agent().expect("fake agent");
        let now = Utc::now();
        let commit = commit_sha(0xc3);
        seed_s3_storage_config("https://s3.nl-ams1.upcloudobjects.com").await;
        let active = seed_station_publication(&commit, '3', 2048, now).await;
        let target = active.station_identity().unwrap().digest();
        let release = active.archive_sha256.clone();
        insert_node_with_roles("dev-restart", "linux", &[("app-dev", "active")]).await;
        db::record_seal_key("dev-restart", &agent.seal_key("dev-restart"))
            .await
            .unwrap();
        crate::presence::test_seen("dev-restart", "0.1.0", now)
            .await
            .unwrap();
        // The host digest matches, but the idle restart of Instance 5 failed.
        record_node_observation(
            &state,
            "dev-restart",
            Some(target),
            Some(observation(
                StationInstall::Current,
                &release,
                &[(5, InstanceStationState::Failed, &release)],
            )),
            now,
        );

        let backoff = Mutex::new(RolloutBackoff::default());
        let r1 = rollout_pass(&state, &backoff, now).await;
        assert_eq!(
            r1.states["dev-restart"],
            orbit_gateway_core::converge::StationRollout::Failed
        );
        assert_eq!(r1.admitted_operations.len(), 1, "{:?}", r1.errors);
        let _ = finished(&state, &r1.admitted_operations[0].1.to_string()).await;

        // The converge finished, yet the Instance still reports the failed restart: back off.
        let r2 = rollout_pass(&state, &backoff, now + TimeDelta::seconds(5)).await;
        assert!(r2.admitted_operations.is_empty());
        assert_eq!(r2.skipped_backoff, vec!["dev-restart"]);
        assert_eq!(r2.retry_after, Some(BACKOFF_INITIAL));
        assert!(!r2.complete());
    }

    /// Promotes a release whose approved `station-linux-x86_64` entry is `commit` with `sha256`
    /// (carried when `commit` is not the release's source commit).
    async fn promote_station(commit: &str, sha256: &str) {
        use super::promoted::tests::{promoted_manifest_with, store};
        store(&promoted_manifest_with(&[(
            promoted::STATION_LINUX,
            commit,
            sha256,
        )]))
        .await;
    }

    /// Records a retained publication of `commit` and promotes it as the approved Linux Station, so
    /// the last seeded publication is the one the Hub pins and rolls out.
    fn seed_station_publication(
        commit: &str,
        sha_char: char,
        bytes: u64,
        at: DateTime<Utc>,
    ) -> impl Future<Output = PublicationRecord> {
        let commit = commit.to_owned();
        async move {
            promote_station(&commit, &sha_char.to_string().repeat(64)).await;
            let filename = Binary::Station(Platform::LinuxX86_64).asset(&commit);
            let paths = ArtifactKey::linux_station()
                .object_paths(&commit, &filename)
                .unwrap();
            config::record_publication(&NewPublication {
                artifact_key: &ArtifactKey::linux_station().as_str(),
                revision: &commit,
                s3_prefix: &paths.prefix,
                archive_filename: &filename,
                archive_sha256: &sha_char.to_string().repeat(64),
                archive_bytes: bytes,
                signing_operation_id: None,
                published_at: at,
            })
            .await
            .unwrap()
        }
    }

    #[laravel::test(app = crate::app::testing)]
    async fn mint_active_station_pin_errors_visibly_when_s3_unconfigured(_app: Application) {
        let now = Utc::now();

        // Even with a recorded publication, unconfigured storage is a named error, never `Ok(None)`.
        seed_station_publication(&commit_sha(0x21), '3', 1024, now).await;
        let err = mint_active_station_pin_at(now, async |_| Ok(true))
            .await
            .expect_err("unconfigured S3 storage must not mint a pin");
        assert_eq!(err, StationPinError::StorageUnconfigured);
        assert_eq!(err.code(), "station.storage_unconfigured");
        assert!(err.is_unavailable());
        assert!(
            err.to_string().contains("not configured"),
            "error must name the missing storage: {err}"
        );
    }

    #[laravel::test(app = crate::app::testing)]
    async fn mint_active_station_pin_errors_visibly_when_nothing_is_published(_app: Application) {
        seed_s3_storage_config("https://s3.nl-ams1.upcloudobjects.com").await;
        promote_station(&commit_sha(0x22), &"3".repeat(64)).await;
        let err = mint_active_station_pin_at(Utc::now(), async |_| Ok(true))
            .await
            .expect_err("no publication must not mint a pin");
        assert_eq!(err, StationPinError::NotPublished);
        assert_eq!(err.code(), "station.not_published");
        assert!(err.is_unavailable());
    }

    /// Records a retained Linux Station publication without promoting it (an independent build).
    async fn record_unpromoted_publication(
        commit: &str,
        sha_char: char,
        bytes: u64,
        at: DateTime<Utc>,
    ) -> PublicationRecord {
        let filename = Binary::Station(Platform::LinuxX86_64).asset(commit);
        let paths = ArtifactKey::linux_station()
            .object_paths(commit, &filename)
            .unwrap();
        config::record_publication(&NewPublication {
            artifact_key: &ArtifactKey::linux_station().as_str(),
            revision: commit,
            s3_prefix: &paths.prefix,
            archive_filename: &filename,
            archive_sha256: &sha_char.to_string().repeat(64),
            archive_bytes: bytes,
            signing_operation_id: None,
            published_at: at,
        })
        .await
        .unwrap()
    }

    #[laravel::test(app = crate::app::testing)]
    async fn mint_pins_latest_active_station_before_first_promotion(_app: Application) {
        let now = Utc::now();
        let commit = commit_sha(0x23);
        seed_s3_storage_config("https://s3.nl-ams1.upcloudobjects.com").await;
        record_unpromoted_publication(&commit, '3', 1024, now).await;
        let pin = mint_active_station_pin_at(now, async |_| Ok(true))
            .await
            .expect("unpromoted Hub must pin latest active Station publication");
        assert_eq!(pin.identity.commit, commit);
        assert_eq!(pin.identity.sha256, "3".repeat(64));
        assert_eq!(pin.identity.bytes, 1024);
    }

    #[laravel::test(app = crate::app::testing)]
    async fn mint_fails_closed_when_active_promotion_is_unreadable(_app: Application) {
        use super::promoted::tests::{promoted_manifest, store};

        let now = Utc::now();
        seed_s3_storage_config("https://s3.nl-ams1.upcloudobjects.com").await;
        record_unpromoted_publication(&commit_sha(0x23), '3', 1024, now).await;
        let mut corrupt: serde_json::Value = serde_json::from_slice(&promoted_manifest()).unwrap();
        corrupt["artifacts"]
            .as_object_mut()
            .unwrap()
            .remove(promoted::DNS);
        store(&orbit_gateway_projects::github::release::manifest::canonical(&corrupt)).await;
        let err = mint_active_station_pin_at(now, async |_| panic!("no floor check"))
            .await
            .expect_err("corrupt promotion must never pin the newest publication");
        assert!(matches!(err, StationPinError::Failed(_)), "{err}");
        assert!(err.to_string().contains(promoted::RELEASE_INVALID), "{err}");
    }

    fn with_idle_host() -> Application {
        crate::app::testing_with(|state| {
            let agent = crate::bus::fake::Agent::new_with_node(|node, kind, params| {
                assert_eq!(kind, action::NODE_CONVERGE);
                assert_eq!(params["host_station"], true);
                Ok(json!({"roles":{}, "state":{
                    "node":node, "observed_at":Utc::now(), "roles":{}, "tools":{}, "settings":"",
                    "station_observation":{"install":"missing",
                        "host":{"active":params["station"]["sha256"],"healthy":true}}
                }}))
            });
            state.bus = Arc::new(
                crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
            );
        })
    }

    #[laravel::test(app = with_idle_host)]
    async fn host_station_rollout_mint_pins_the_approved_carried_station_never_a_newer_publication(
        app: Application,
    ) {
        use super::promoted::tests::SOURCE;

        let now = Utc::now();
        let carried = commit_sha(0x24);
        let newer = commit_sha(0x25);
        seed_s3_storage_config("https://s3.nl-ams1.upcloudobjects.com").await;
        // The promotion carries an older Station build; a newer unpromoted build is published later.
        seed_station_publication(&carried, '4', 1024, now - TimeDelta::hours(1)).await;
        record_unpromoted_publication(&newer, '5', 2048, now).await;
        let approved = promoted::linux_station().await.unwrap().unwrap();
        assert_eq!(approved.built_at, carried);
        assert_ne!(
            approved.built_at, SOURCE,
            "the entry keeps its own build commit"
        );

        let checked = StdMutex::new(Vec::new());
        let pin = mint_active_station_pin_at(now, |commit| {
            checked.lock().unwrap().push(commit);
            async { Ok(true) }
        })
        .await
        .unwrap();
        let checked = checked.into_inner().unwrap();
        assert_eq!(pin.identity.commit, carried);
        assert_eq!(pin.identity.sha256, "4".repeat(64));
        assert_eq!(pin.identity.bytes, 1024);
        assert_eq!(
            checked,
            std::slice::from_ref(&carried),
            "the floor applies to the approved build"
        );

        let state = test_state(&app).await;
        let agent = state.bus.agent().unwrap();
        let release = super::super::service().await.unwrap();
        let name = "standalone";
        insert_node_with_roles(name, "linux", &[]).await;
        db::set_nats_key(name, "key-standalone").await.unwrap();
        db::record_seal_key(name, &agent.seal_key(name))
            .await
            .unwrap();
        crate::presence::test_seen(name, "0.1.0", now)
            .await
            .unwrap();
        let backoff = Mutex::new(RolloutBackoff::default());
        let woke = async || futures::poll!(std::pin::pin!(release.wake.notified())).is_ready();
        let mut initial = observation(StationInstall::Missing, "unused", &[]);
        initial.active = None;
        initial.host = Some(orbit_proto::station::HostStationObservation {
            active: Some(pin.identity.sha256.clone()),
            healthy: true,
            pending: None,
        });
        record_node_observation(&state, name, None, Some(initial), now);
        let mut report = state.node_states.latest(name).unwrap();
        report.roles.clear();
        report.boot_id = Some(Uuid::new_v4());
        let put = async |seq, sha: &str| {
            let mut observed = report.clone();
            observed.seq = seq;
            observed.observed_at = Utc::now();
            observed
                .station_observation
                .as_mut()
                .unwrap()
                .host
                .as_mut()
                .unwrap()
                .active = Some(sha.into());
            assert!(
                crate::presence::test_node_state_put(&state, observed, Utc::now(), false).await
            );
        };
        let manual = async || {
            let order = crate::api::transaction(async || {
                crate::api::converge::admit_node(&state, name, Some(&[]), false).await
            })
            .await
            .unwrap();
            let id = order.operation.id.to_string();
            order.start(&state);
            assert_eq!(finished(&state, &id).await["status"], "succeeded");
        };
        put(1, &pin.identity.sha256).await;
        assert!(!woke().await);
        assert_eq!(
            rollout_pass(&state, &backoff, now).await.outcome(),
            ReconcileOutcome::Idle
        );
        manual().await;
        assert!(agent.runs().is_empty());

        // The service moves between two healthy revisions while the worker is idle.
        // No webhook, disconnect or failed health probe announces this drift.
        put(2, &"5".repeat(64)).await;
        assert!(woke().await);
        let pass = rollout_pass(&state, &backoff, now).await;
        assert_eq!(pass.admitted_operations.len(), 1);
        let done = finished(&state, &pass.admitted_operations[0].1.to_string()).await;
        assert_eq!(done["status"], "succeeded");
        let runs = agent.runs();
        assert_eq!(runs.len(), 1);
        let params = &runs[0].params;
        assert_eq!(params["roles"], json!([]));
        assert_eq!(params["host_station"], true);
        let dispatched: StationPin = serde_json::from_value(params["station"].clone()).unwrap();
        assert_eq!(dispatched.identity, pin.identity);
        dispatched.validate().unwrap();
        put(3, &pin.identity.sha256).await;
        assert!(woke().await);
        let quiet = rollout_pass(&state, &backoff, now).await;
        assert_eq!(quiet.states[name], StationRollout::Current);
        assert_eq!(quiet.outcome(), ReconcileOutcome::Idle);
        put(4, &pin.identity.sha256).await;
        assert!(!woke().await);
        manual().await;
        assert_eq!(agent.runs().len(), 1);

        // The approved build pruned from retention: nothing is pinned, never the newer build.
        config::mark_publication_pruned(&ArtifactKey::linux_station().as_str(), &carried, now)
            .await
            .unwrap();
        let err = mint_active_station_pin_at(now, async |_| Ok(true))
            .await
            .unwrap_err();
        assert_eq!(err, StationPinError::NotPublished);
    }

    #[laravel::test(app = crate::app::testing)]
    async fn mint_refuses_a_publication_that_is_not_the_promoted_digest(_app: Application) {
        let now = Utc::now();
        let commit = commit_sha(0x26);
        seed_s3_storage_config("https://s3.nl-ams1.upcloudobjects.com").await;
        record_unpromoted_publication(&commit, '6', 1024, now).await;
        promote_station(&commit, &"7".repeat(64)).await;
        let err = mint_active_station_pin_at(now, async |_| Ok(true))
            .await
            .unwrap_err();
        assert!(matches!(err, StationPinError::DigestMismatch(_)), "{err}");
        assert_eq!(err.code(), "station.promoted_digest_mismatch");
        assert!(!err.is_unavailable(), "a tampered publication is a fault");
    }

    #[laravel::test(app = with_station_agent)]
    async fn reconcile_rolls_out_latest_when_unpromoted_only_approved_when_promoted_and_fails_closed_when_corrupt(
        app: Application,
    ) {
        use super::promoted::tests::{promoted_manifest, store};

        let state = test_state(&app).await;
        let agent = state.bus.agent().expect("fake agent");
        let now = Utc::now();
        let approved = commit_sha(0x27);
        let newer = commit_sha(0x28);
        seed_s3_storage_config("https://s3.nl-ams1.upcloudobjects.com").await;
        insert_node_with_roles("dev-drifted", "linux", &[("app-dev", "active")]).await;
        db::record_seal_key("dev-drifted", &agent.seal_key("dev-drifted"))
            .await
            .unwrap();
        crate::presence::test_seen("dev-drifted", "0.1.0", now)
            .await
            .unwrap();
        record_node_state(&state, "dev-drifted", None, now);
        record_unpromoted_publication(&approved, '8', 1024, now - TimeDelta::hours(1)).await;
        record_unpromoted_publication(&newer, '9', 2048, now).await;

        let backoff = Mutex::new(RolloutBackoff::default());
        // Before first promotion: rolls out the latest active publication (`newer`).
        let report = reconcile_with(
            &state,
            &backoff,
            Some(now),
            async |_| Ok(None),
            async |_, _| unreachable!(),
            |_| async { unreachable!() },
            async |_| Ok(()),
            async |_| Ok(true),
        )
        .await;
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert!(!report.promotion_refused);
        assert_eq!(report.active_commit.as_deref(), Some(newer.as_str()));
        assert_eq!(report.admitted_operations.len(), 1);
        let _ = finished(&state, &report.admitted_operations[0].1.to_string()).await;

        // Once promoted: rolls out strictly the promoted build, never the newer unpromoted one.
        promote_station(&approved, &"8".repeat(64)).await;
        let report = reconcile_with(
            &state,
            &backoff,
            Some(now),
            async |_| Ok(None),
            async |_, _| unreachable!(),
            |_| async { unreachable!() },
            async |_| Ok(()),
            async |_| Ok(true),
        )
        .await;
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.active_commit.as_deref(), Some(approved.as_str()));
        assert_eq!(report.admitted_operations.len(), 1);
        let _ = finished(&state, &report.admitted_operations[0].1.to_string()).await;

        // Corrupt active promotion: fails closed, never falls back to latest active publication.
        let mut corrupt: serde_json::Value = serde_json::from_slice(&promoted_manifest()).unwrap();
        corrupt["artifacts"]
            .as_object_mut()
            .unwrap()
            .remove(promoted::DNS);
        store(&orbit_gateway_projects::github::release::manifest::canonical(&corrupt)).await;
        let report = reconcile_with(
            &state,
            &backoff,
            Some(now),
            async |_| Ok(None),
            async |_, _| unreachable!(),
            |_| async { unreachable!() },
            async |_| Ok(()),
            async |_| Ok(true),
        )
        .await;
        assert!(report.admitted_operations.is_empty());
        assert!(report.promotion_refused);
        assert_eq!(report.active_commit, None);
        assert!(
            report
                .errors
                .iter()
                .any(|e| e.contains("station.unpromoted") && e.contains(promoted::RELEASE_INVALID)),
            "{:?}",
            report.errors
        );
    }

    #[laravel::test(app = with_station_agent)]
    async fn an_older_approved_station_behind_a_newer_legacy_publication_is_mirrored_and_rolled_out(
        app: Application,
    ) {
        let state = test_state(&app).await;
        let agent = state.bus.agent().expect("fake agent");
        let now = Utc::now();
        let legacy = commit_sha(0x29);
        let approved = commit_sha(0x2a);
        seed_s3_storage_config("https://s3.nl-ams1.upcloudobjects.com").await;
        insert_node_with_roles("dev-drifted", "linux", &[("app-dev", "active")]).await;
        db::record_seal_key("dev-drifted", &agent.seal_key("dev-drifted"))
            .await
            .unwrap();
        crate::presence::test_seen("dev-drifted", "0.1.0", now)
            .await
            .unwrap();
        record_node_state(&state, "dev-drifted", None, now);
        // Before its first promotion the Hub mirrored a newer latest-green Station build.
        record_unpromoted_publication(&legacy, '9', 2048, now - TimeDelta::hours(1)).await;
        // The promotion approves an older (or carried) build that is not retained yet.
        let preview_dir = tempfile::tempdir().unwrap();
        let preview = valid_station_download(preview_dir.path());
        promote_station(&approved, &preview.sha256).await;
        // Without the approved publication nothing is pinned, and never the legacy build.
        assert_eq!(
            mint_active_station_pin_at(now, async |_| Ok(true)).await,
            Err(StationPinError::NotPublished)
        );
        assert_eq!(
            approved_station_to_mirror().await.unwrap().as_deref(),
            Some(approved.as_str())
        );

        let backoff = Mutex::new(RolloutBackoff::default());
        let downloads = StdMutex::new(Vec::new());
        let report = reconcile_with(
            &state,
            &backoff,
            Some(now),
            async |previous| {
                assert_eq!(previous.as_deref(), Some(legacy.as_str()));
                approved_station_to_mirror().await
            },
            async |commit, staging_dir| {
                downloads.lock().unwrap().push(commit.clone());
                check_promoted_station(&commit, Some(valid_station_download(&staging_dir))).await
            },
            |verified| async move {
                let paths = ArtifactKey::linux_station()
                    .object_paths(&verified.commit, &verified.filename)
                    .expect("paths");
                config::record_publication(&NewPublication {
                    artifact_key: &ArtifactKey::linux_station().as_str(),
                    revision: &verified.commit,
                    s3_prefix: &paths.prefix,
                    archive_filename: &verified.filename,
                    archive_sha256: &verified.sha256,
                    archive_bytes: verified.bytes,
                    signing_operation_id: None,
                    published_at: now,
                })
                .await
                .map_err(|e| e.to_string())
            },
            async |_| Ok(()),
            async |_| Ok(true),
        )
        .await;
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(
            downloads.into_inner().unwrap(),
            std::slice::from_ref(&approved)
        );
        assert_eq!(report.mirrored_commit.as_deref(), Some(approved.as_str()));
        assert_eq!(report.active_commit.as_deref(), Some(approved.as_str()));
        assert_eq!(report.admitted_operations.len(), 1);
        let _ = finished(&state, &report.admitted_operations[0].1.to_string()).await;

        // Once retained it is not mirrored again, and it is the pinned Station.
        assert_eq!(approved_station_to_mirror().await.unwrap(), None);
        let pin = mint_active_station_pin_at(now, async |_| Ok(true))
            .await
            .unwrap();
        assert_eq!(pin.identity.commit, approved);
        assert_eq!(pin.identity.sha256, preview.sha256);
    }

    #[laravel::test(app = crate::app::testing)]
    async fn station_mirror_falls_back_to_latest_green_unpromoted_and_fails_closed_when_corrupt(
        _app: Application,
    ) {
        use super::promoted::tests::{promoted_manifest, store};

        let green = commit_sha(0x2b);
        // Before first promotion: falls back to legacy latest-green selection.
        let selected = station_to_mirror_with(async || Ok(Some(green.clone())))
            .await
            .unwrap();
        assert_eq!(selected.as_deref(), Some(green.as_str()));
        assert_eq!(approved_station_to_mirror().await.unwrap(), None);

        // Corrupt active promotion: fails closed without calling legacy.
        let mut corrupt: serde_json::Value = serde_json::from_slice(&promoted_manifest()).unwrap();
        corrupt["artifacts"]
            .as_object_mut()
            .unwrap()
            .remove(promoted::DNS);
        store(&orbit_gateway_projects::github::release::manifest::canonical(&corrupt)).await;
        let err = station_to_mirror_with(async || {
            panic!("legacy must not be called when active promotion is corrupt")
        })
        .await
        .unwrap_err();
        assert!(err.starts_with(promoted::RELEASE_INVALID), "{err}");
    }

    #[laravel::test(app = with_station_agent)]
    async fn promote_refuses_unfetchable_retained_station_artifact(app: Application) {
        let state = test_state(&app).await;
        let agent = state.bus.agent().expect("fake agent");
        let now = Utc::now();
        let carried = commit_sha(0x31);
        let selected = commit_sha(0x32);

        seed_s3_storage_config("https://s3.nl-ams1.upcloudobjects.com").await;
        insert_node_with_roles("dev-drifted", "linux", &[("app-dev", "active")]).await;
        db::record_seal_key("dev-drifted", &agent.seal_key("dev-drifted"))
            .await
            .unwrap();
        crate::presence::test_seen("dev-drifted", "0.1.0", now)
            .await
            .unwrap();
        record_node_state(&state, "dev-drifted", None, now);

        seed_station_publication(&carried, '4', 1024, now - TimeDelta::hours(1)).await;
        seed_station_publication(&selected, '5', 2048, now).await;

        let backoff = Mutex::new(RolloutBackoff::default());
        let pass = async |missing: Option<String>| {
            let checked = StdMutex::new(Vec::<String>::new());
            let report = reconcile_with(
                &state,
                &backoff,
                Some(now),
                async |_| Ok(None),
                async |_, _| unreachable!(),
                |_| async { unreachable!() },
                async |record: PublicationRecord| {
                    checked.lock().unwrap().push(record.revision.clone());
                    if missing.as_deref() == Some(record.revision.as_str()) {
                        Err(format!(
                            "retained Linux Station archive {} is missing from S3",
                            record.archive_key()
                        ))
                    } else {
                        Ok(())
                    }
                },
                async |_| Ok(true),
            )
            .await;
            (report, checked.into_inner().unwrap())
        };

        // A missing carried-forward artifact refuses the promotion of the selected release.
        let (report, checked) = pass(Some(carried.clone())).await;
        assert_eq!(
            checked,
            vec![selected.clone(), carried.clone()],
            "selected first, then every carried-forward release"
        );
        assert!(report.promotion_refused);
        assert!(report.admitted_operations.is_empty(), "{report:?}");
        assert_eq!(report.retry_after, Some(SOURCE_ERROR_RETRY_DELAY));
        assert!(
            report
                .errors
                .iter()
                .any(|e| e.starts_with("station.retention_unverified") && e.contains(&carried)),
            "{:?}",
            report.errors
        );

        // A missing selected artifact refuses the promotion too.
        let (report, _) = pass(Some(selected.clone())).await;
        assert!(report.promotion_refused);
        assert!(report.admitted_operations.is_empty(), "{report:?}");
        assert!(
            report.errors.iter().any(|e| e.contains(&selected)),
            "{:?}",
            report.errors
        );
        assert!(
            agent.runs().iter().all(|r| r.kind != action::NODE_CONVERGE),
            "no converge may be dispatched while retention is unverified"
        );

        // The refusal is audited with a named code.
        let audited = db::sql(
            "SELECT COUNT(*) FROM activities WHERE error_code = 'station.retention_unverified'",
        )
        .unwrap()
        .select_one()
        .await
        .unwrap()
        .expect("count row");
        let audited: i64 = audited.try_get(0).unwrap();
        assert_eq!(audited, 2);

        // Once every retained artifact is fetchable, the selected release is promoted.
        let (report, _) = pass(None).await;
        assert!(!report.promotion_refused);
        assert!(report.errors.is_empty(), "{:?}", report.errors);
        assert_eq!(report.active_commit.as_deref(), Some(selected.as_str()));
        assert_eq!(report.admitted_operations.len(), 1);
        let done = finished(&state, &report.admitted_operations[0].1.to_string()).await;
        assert_eq!(done["status"], "succeeded", "{done}");
    }

    #[tokio::test]
    async fn station_floor_is_a_commit_identity_never_a_version() {
        // The floor is the reader-complete merge of PR #540, addressed by its full commit.
        assert_eq!(
            STATION_FLOOR_COMMIT,
            "a89625ca6d5dfee7b1d223e574b3644ee67f89e4"
        );
        assert!(super::super::install::is_hex(STATION_FLOOR_COMMIT, 40));

        // The floor commit itself satisfies the floor without asking GitHub.
        let mut never = async |_: String| -> Result<bool, String> {
            panic!("the floor commit needs no ancestry lookup")
        };
        assert_eq!(
            check_floor(STATION_FLOOR_COMMIT, &mut never).await,
            Ok(true)
        );

        // Any other commit is decided by ancestry alone: Conn Server's unchanged `0.7.7` version
        // plays no part, so a build that reports `0.7.7` but predates the floor is refused.
        let below = commit_sha(0x51);
        let asked = StdMutex::new(0);
        let mut ancestry = async |commit: String| {
            *asked.lock().unwrap() += 1;
            assert_eq!(commit, below);
            Ok(false)
        };
        assert_eq!(check_floor(&below, &mut ancestry).await, Ok(false));
        assert_eq!(check_floor(&below, &mut ancestry).await, Ok(false));
        assert_eq!(*asked.lock().unwrap(), 1, "a definite verdict is cached");

        // A lookup error is never cached and never satisfies the floor.
        let unknown = commit_sha(0x52);
        let mut unavailable =
            async |_: String| -> Result<bool, String> { Err("github unavailable".into()) };
        assert!(check_floor(&unknown, &mut unavailable).await.is_err());
        assert_eq!(floor_verdict(&unknown), None);

        // Both floor outcomes leave the converge without a pin, visibly and by name.
        for (err, code) in [
            (
                StationPinError::BelowFloor(below.clone()),
                "station.below_floor",
            ),
            (
                StationPinError::FloorUnverified(unknown.clone()),
                "station.floor_unverified",
            ),
        ] {
            assert_eq!(err.code(), code);
            assert!(err.is_unavailable());
            let text = err.to_string();
            assert!(text.starts_with(code), "{text}");
            assert!(text.contains(STATION_FLOOR_COMMIT), "{text}");
        }
    }

    #[laravel::test(app = crate::app::testing)]
    async fn mint_active_station_pin_refuses_active_release_below_floor(_app: Application) {
        let now = Utc::now();
        seed_s3_storage_config("https://s3.nl-ams1.upcloudobjects.com").await;

        // Ancestry unavailable: no pin, and the verdict stays unknown for the next attempt.
        let unverified = commit_sha(0x61);
        seed_station_publication(&unverified, '6', 1024, now - TimeDelta::hours(2)).await;
        let err = mint_active_station_pin_at(now, async |_| Err("github unavailable".into()))
            .await
            .expect_err("an unverified commit must not be pinned");
        assert_eq!(err, StationPinError::FloorUnverified(unverified.clone()));
        assert!(err.is_unavailable());

        // An active release below the floor (rolled back past it) is refused by name.
        let below = commit_sha(0x62);
        seed_station_publication(&below, '7', 1024, now - TimeDelta::hours(1)).await;
        let err = mint_active_station_pin_at(now, async |commit| {
            assert_eq!(commit, below);
            Ok(false)
        })
        .await
        .expect_err("a Station below the floor must not be pinned");
        assert_eq!(err, StationPinError::BelowFloor(below.clone()));
        assert_eq!(err.code(), "station.below_floor");

        // A release at or above the floor is pinned.
        let above = commit_sha(0x63);
        seed_station_publication(&above, '8', 1024, now).await;
        let pin = mint_active_station_pin_at(now, async |_| Ok(true))
            .await
            .expect("a Station at or above the floor is pinned");
        assert_eq!(pin.identity.commit, above);
    }

    #[laravel::test(app = with_station_agent)]
    async fn reconcile_rejects_mirroring_or_rolling_back_below_station_floor(app: Application) {
        let state = test_state(&app).await;
        let agent = state.bus.agent().expect("fake agent");
        let now = Utc::now();
        let floor_ok = commit_sha(0x71);
        let rollback = commit_sha(0x72);
        let candidate = commit_sha(0x73);

        seed_s3_storage_config("https://s3.nl-ams1.upcloudobjects.com").await;
        insert_node_with_roles("dev-drifted", "linux", &[("app-dev", "active")]).await;
        db::record_seal_key("dev-drifted", &agent.seal_key("dev-drifted"))
            .await
            .unwrap();
        crate::presence::test_seen("dev-drifted", "0.1.0", now)
            .await
            .unwrap();
        record_node_state(&state, "dev-drifted", None, now);

        // A reader-capable release is retained, then an older pre-floor artifact becomes the
        // newest active publication: a rollback past the floor.
        seed_station_publication(&floor_ok, '9', 1024, now - TimeDelta::hours(1)).await;
        seed_station_publication(&rollback, 'a', 1024, now).await;

        let floor = |commit: String| {
            let below = [rollback.clone(), candidate.clone()];
            async move { Ok(!below.contains(&commit)) }
        };
        let backoff = Mutex::new(RolloutBackoff::default());
        let report = reconcile_with(
            &state,
            &backoff,
            Some(now),
            async |previous| {
                assert_eq!(previous.as_deref(), Some(rollback.as_str()));
                // Discovery offers a green build that predates the floor.
                Ok(Some(candidate.clone()))
            },
            async |_, _| panic!("a candidate below the floor is never downloaded"),
            |_| async { panic!("a candidate below the floor is never published") },
            async |_| Ok(()),
            floor,
        )
        .await;

        assert_eq!(report.mirrored_commit, None);
        assert_eq!(report.active_commit.as_deref(), Some(rollback.as_str()));
        assert!(report.promotion_refused);
        assert!(report.admitted_operations.is_empty(), "{report:?}");
        for commit in [&candidate, &rollback] {
            assert!(
                report
                    .errors
                    .iter()
                    .any(|e| e.starts_with("station.below_floor") && e.contains(commit.as_str())),
                "{:?}",
                report.errors
            );
        }
        assert!(
            agent.runs().iter().all(|r| r.kind != action::NODE_CONVERGE),
            "no converge may roll a node back below the floor"
        );
        let audited =
            db::sql("SELECT COUNT(*) FROM activities WHERE error_code = 'station.below_floor'")
                .unwrap()
                .select_one()
                .await
                .unwrap()
                .expect("count row");
        let audited: i64 = audited.try_get(0).unwrap();
        assert_eq!(audited, 2);

        // The cached verdict keeps the converge path from pinning the rolled-back release.
        assert_eq!(
            mint_active_station_pin_at(now, async |_: String| -> Result<bool, String> {
                panic!("verdict is cached")
            })
            .await,
            Err(StationPinError::BelowFloor(rollback.clone()))
        );

        // An ancestry lookup failure refuses the promotion too, and retries.
        let unverified = commit_sha(0x74);
        seed_station_publication(&unverified, 'b', 1024, now + TimeDelta::seconds(1)).await;
        let report = reconcile_with(
            &state,
            &backoff,
            Some(now),
            async |_| Ok(None),
            async |_, _| unreachable!(),
            |_| async { unreachable!() },
            async |_| Ok(()),
            async |_| Err("github unavailable".to_owned()),
        )
        .await;
        assert!(report.promotion_refused);
        assert!(report.admitted_operations.is_empty(), "{report:?}");
        assert_eq!(report.retry_after, Some(SOURCE_ERROR_RETRY_DELAY));
        assert!(
            report
                .errors
                .iter()
                .any(|e| e.starts_with("station.floor_unverified") && e.contains(&unverified)),
            "{:?}",
            report.errors
        );
    }

    #[test]
    fn mint_active_station_pin_url_is_never_leaked_in_debug() {
        let pin = StationPin {
            identity: StationIdentity {
                commit: commit_sha(0x11),
                sha256: "a".repeat(64),
                bytes: 1234,
            },
            url: "https://s3.nl-ams1.upcloudobjects.com/orbit-releases/linux/station/a/file.tar.gz?X-Amz-Signature=topsecret123".into(),
        };
        let dbg = format!("{pin:?}");
        assert!(!dbg.contains("topsecret123"), "{dbg}");
        assert!(!dbg.contains("X-Amz-Signature"), "{dbg}");
    }

    #[tokio::test]
    async fn coordinator_clears_in_flight_on_panic_and_has_no_spurious_cold_spawn_wake() {
        use std::sync::atomic::AtomicUsize;

        let coord = Arc::new(ReconcileCoordinator::new());

        // 1. Cold `notify_if_in_flight` while idle must NOT store a stale Notify permit.
        coord.notify_if_in_flight();

        // 2. Cold `try_enter` + `RetryAfter(80ms)` must genuinely sleep (no 0s spurious wake).
        assert!(coord.try_enter());
        let passes = Arc::new(AtomicUsize::new(0));
        let started = tokio::time::Instant::now();
        {
            let passes = Arc::clone(&passes);
            coord
                .run_loop(move || {
                    let count = passes.fetch_add(1, Ordering::AcqRel);
                    async move {
                        if count == 0 {
                            ReconcileOutcome::RetryAfter(Duration::from_millis(80))
                        } else {
                            ReconcileOutcome::Idle
                        }
                    }
                })
                .await;
        }
        assert_eq!(passes.load(Ordering::Acquire), 2);
        assert!(
            started.elapsed() >= Duration::from_millis(60),
            "cold spawn must not wake immediately on a stale Notify permit; elapsed={:?}",
            started.elapsed()
        );
        assert!(!coord.in_flight.load(Ordering::Acquire));

        // 3. Panic inside worker task must release `in_flight` via `PanicGuard` so subsequent
        //    `try_enter` succeeds immediately instead of wedging until Gateway restarts.
        assert!(coord.try_enter());
        let coord_for_panic = Arc::clone(&coord);
        let handle = tokio::spawn(async move {
            coord_for_panic
                .run_loop(|| async {
                    panic!("simulated panic in station reconcile");
                })
                .await;
        });
        assert!(handle.await.is_err(), "panic task must unwind");
        assert!(
            !coord.in_flight.load(Ordering::Acquire),
            "PanicGuard must clear in_flight on unwind"
        );
        assert!(
            coord.try_enter(),
            "subsequent try_enter must succeed after panic cleanup"
        );
        assert!(!coord.should_continue_or_release());
    }

    #[laravel::test(app = crate::app::testing)]
    async fn station_mirrors_only_the_promoted_build_with_its_promoted_digest(_app: Application) {
        use super::promoted::tests::{OLDER, SOURCE, promoted_manifest, store};

        let download = |sha256: &str| Download {
            file: tempfile::NamedTempFile::new().unwrap(),
            sha256: sha256.to_owned(),
        };
        // Before the first promotion, downloads pass unchanged.
        let before = check_promoted_station(OLDER, Some(download(&"0".repeat(64)))).await;
        assert!(before.unwrap().is_some());

        store(&promoted_manifest()).await;
        let approved = promoted::approved(promoted::STATION_LINUX)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(approved.built_at, SOURCE);
        // The promoted commit with the promoted digest is mirrored.
        let ok = check_promoted_station(SOURCE, Some(download(&approved.sha256))).await;
        assert!(ok.unwrap().is_some());
        // A tampered asset at the promoted commit is refused.
        let tampered = check_promoted_station(SOURCE, Some(download(&"0".repeat(64)))).await;
        assert!(
            tampered
                .unwrap_err()
                .contains("station.promoted_digest_mismatch")
        );
        // Another commit, such as an independent newer green build, is never mirrored.
        let other = check_promoted_station(OLDER, Some(download(&approved.sha256))).await;
        assert!(other.unwrap_err().contains("station.not_promoted"));
        // A vanished archive stays a vanished archive.
        assert!(
            check_promoted_station(SOURCE, None)
                .await
                .unwrap()
                .is_none()
        );
    }
}
