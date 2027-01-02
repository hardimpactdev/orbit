//! Automatic Hub Linux Conn Server (`conn-server`) discovery, UpCloud S3 mirroring, max-5
//! retention pruning, presigned URL minting, and host and Instance fleet rollout.
//!
//! Architecture & invariants:
//! - Runs strictly error-isolated, non-blocking, and single-flight coalesced so Conn Server sync
//!   errors never delay or pause Hub, Agent, macOS Signing, or Polar automation.
//! - Discovers newer green Linux Conn Server builds (`conn-server-<sha>-linux-x86_64.tar.gz` and
//!   `conn-server-<sha>-linux-aarch64.tar.gz`, each with `.sha256`) on `builds-main` independently
//!   of Hub/Agent commits, so a Conn Server-only merge on `main` rolls out automatically without
//!   rebuilding `orbit-agent` or restarting Hub.
//! - Verifies exact byte count, streaming SHA-256 against the `.sha256` sidecar, static matching-arch
//!   ELF executable (`x86_64` or `aarch64`, no `PT_INTERP`), and archive structure (`gzip` + `tar`,
//!   single top-level directory containing executable `conn-server`, `chrome.json`,
//!   `sdk-host/index.mjs`, with zero symlinks, hard links, or path traversal) before streaming to
//!   UpCloud S3 (`ArtifactKey::linux_conn_server_for_arch(arch)`) and pruning to max-5 revisions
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
use orbit_hub_core::converge::{
    ConnServerRollout, conn_server_rollout, host_conn_server_rollout, host_provider_pending,
};
use orbit_hub_core::db::{self, Status, activities::NewActivity};
use orbit_hub_core::release_storage::{
    ArtifactKey, MULTIPART_CHUNK_BYTES, PruneOptions, PublicationRecord, PublishOutcome,
    PublishRequest, ReleaseStorageConfig, config, http_client, publish_artifact_with_options,
    run_prune_with_config,
};
use orbit_proto::conn_server::{ConnServerIdentity, ConnServerPin, MAX_CONN_SERVER_BYTES};
use orbit_proto::role_settings::LinuxArchitecture;
use serde_json::{Value, json};
use tokio::sync::Notify;
use tokio::time;
use uuid::Uuid;

use crate::AppState;
use crate::github::release::{Binary, CHECK_TIMEOUT, Download, Platform};

/// The oldest Linux Conn Server commit Hub may pin, mirror or roll back to: the merge of PR #540, the first `main`
/// commit whose Conn Server carries the complete saved-folder reader and launch stack.
///
/// Conn Server artifacts are commit-addressed, so the floor is a commit identity, never a version: a Conn Server is at or
/// above the floor only when its commit equals this one or descends from it on `refs/heads/main`. Conn Server's
/// Cargo version (`0.7.7`) stays the same across rolling builds and never satisfies the floor on its own.
pub(crate) const CONN_SERVER_FLOOR_COMMIT: &str = "a89625ca6d5dfee7b1d223e574b3644ee67f89e4";

/// Presigned GET URL validity window minted at `node.converge` dispatch time (35 minutes).
pub(crate) const CONN_SERVER_PRESIGN_TTL_SECS: u64 = 35 * 60;

const AUDIT_COMMAND: &str = "hub:conn-server-delivery:sync";
const AUDIT_PATH: &str = "/api/v1/hub/release-automation";

/// Upper bound on tar entries inspected during Hub sanity verification.
const MAX_ARCHIVE_INSPECT_ENTRIES: usize = 100_000;
/// Upper bound on decompressed tar bytes scanned during Hub sanity verification (`2 * MAX_CONN_SERVER_BYTES`).
const MAX_DECOMPRESSED_ARCHIVE_BYTES: u64 = MAX_CONN_SERVER_BYTES.saturating_mul(2);
/// Upper bound on ELF program header table bytes read during static binary verification.
const MAX_ELF_PHDR_BYTES: u64 = 1024 * 1024;
const ELF_MAGIC: [u8; 4] = *b"\x7fELF";
const ELF_CLASS_64: u8 = 2;
const ELF_DATA_LSB: u8 = 1;
const ELF_TYPE_EXEC: u16 = 2;
const ELF_TYPE_DYN: u16 = 3;
const ELF_MACHINE_X86_64: u16 = 62;
const ELF_MACHINE_AARCH64: u16 = 183;
const ELF_PT_INTERP: u32 = 3;

/// Initial backoff after a failed or non-advancing Conn Server converge attempt on a node.
const BACKOFF_INITIAL: Duration = Duration::from_secs(60);
/// Maximum capped backoff between retries for a single node on the same target digest.
const BACKOFF_MAX: Duration = Duration::from_secs(30 * 60);
/// Retry delay when an eligible Linux node is temporarily busy.
const BUSY_RETRY_DELAY: Duration = Duration::from_secs(30);
/// Retry delay after a transient GitHub or S3 error.
const SOURCE_ERROR_RETRY_DELAY: Duration = Duration::from_secs(60);
/// Delay before re-reading a node whose Conn Server rollout waits on the Orbit Agent: a deferred Conn
/// Server, or a fresh report that cannot show the Conn Server.
const OBSERVE_RETRY_DELAY: Duration = Duration::from_secs(60);

/// Process-local single-flight coordinator for background Linux Conn Server sync & rollout.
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

/// Process-local floor verdicts per Conn Server commit: whether it is [`CONN_SERVER_FLOOR_COMMIT`] or descends from it on
/// `refs/heads/main`. Ancestry on protected `main` is immutable, so a verdict never expires; only a definite answer
/// is cached, never a lookup error.
fn floor_verdicts() -> &'static Mutex<HashMap<String, bool>> {
    static VERDICTS: OnceLock<Mutex<HashMap<String, bool>>> = OnceLock::new();
    VERDICTS.get_or_init(Mutex::default)
}

/// The known floor verdict for `commit`: `Some(true)` at or above [`CONN_SERVER_FLOOR_COMMIT`], `Some(false)` below it,
/// `None` when not yet verified.
fn floor_verdict(commit: &str) -> Option<bool> {
    if commit == CONN_SERVER_FLOOR_COMMIT {
        return Some(true);
    }
    floor_verdicts()
        .lock()
        .expect("Conn Server floor verdict lock")
        .get(commit)
        .copied()
}

fn record_floor_verdict(commit: &str, at_or_above: bool) {
    floor_verdicts()
        .lock()
        .expect("Conn Server floor verdict lock")
        .insert(commit.to_owned(), at_or_above);
}

/// Whether `commit` is at or above [`CONN_SERVER_FLOOR_COMMIT`], asking `meets_floor` (commit ancestry on `main`) only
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

/// Production floor check: `commit` equals [`CONN_SERVER_FLOOR_COMMIT`] or descends from it on `refs/heads/main`.
async fn conn_server_meets_floor(
    github_api: &str,
    release: &super::Service,
    commit: &str,
) -> Result<bool, String> {
    if commit == CONN_SERVER_FLOOR_COMMIT {
        return Ok(true);
    }
    time::timeout(
        CHECK_TIMEOUT,
        release
            .source
            .is_same_or_descendant_on_main(github_api, commit, CONN_SERVER_FLOOR_COMMIT),
    )
    .await
    .unwrap_or(Err(crate::github::GitHubError::Unavailable))
    .map_err(|err| err.to_string())
}

fn below_floor_message(commit: &str) -> String {
    format!(
        "conn_server.below_floor: refusing to pin or roll back to Linux Conn Server {commit}: it is not {CONN_SERVER_FLOOR_COMMIT} \
         (the reader-capable Conn Server floor) or a descendant of it on main"
    )
}

/// Signals any in-flight Linux Conn Server reconciler that a relevant GitHub webhook arrived.
/// Never spawns tasks, performs network I/O, or stores a stale permit when idle.
pub(crate) fn notify_webhook() {
    coordinator().notify_if_in_flight();
}

/// Triggers a non-blocking, single-flight coalesced, error-isolated Linux Conn Server sync & rollout
/// pass. Safe to call on every `builds-main` webhook wakeup and periodic automation tick.
pub(crate) fn spawn_reconcile(app_state: AppState, release: super::Service) {
    let coord = coordinator();
    if !coord.try_enter() {
        return;
    }

    laravel::task::spawn(async move {
        let coord = coordinator();
        coord
            .run_loop(|| reconcile_once(&app_state, &release, &coord.backoff))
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

/// Why [`mint_active_conn_server_pin`] could not mint a verified Linux Conn Server pin.
///
/// Every variant is a visible, named outcome: callers decide whether the missing pin is fatal
/// (a new development instance needs one) or tolerable (an existing instance keeps its Conn Server).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ConnServerPinError {
    /// UpCloud S3 release artifact storage is not configured on this Hub.
    StorageUnconfigured,
    /// S3 storage is configured, but no active Linux Conn Server release is published there yet.
    NotPublished,
    /// The active Linux Conn Server publication row does not form a valid Conn Server identity.
    InvalidPublication(String),
    /// The active Linux Conn Server commit is older than [`CONN_SERVER_FLOOR_COMMIT`]: Hub never pins it.
    BelowFloor(String),
    /// Hub could not verify that the active Linux Conn Server commit is at or above
    /// [`CONN_SERVER_FLOOR_COMMIT`] (GitHub unavailable), so it pins nothing this time.
    FloorUnverified(String),
    /// Storage configuration, the publication ledger or presigning failed.
    Failed(String),
}

impl ConnServerPinError {
    /// Stable machine-readable code for this outcome.
    pub(crate) fn code(&self) -> &'static str {
        match self {
            Self::StorageUnconfigured => "conn_server.storage_unconfigured",
            Self::NotPublished => "conn_server.not_published",
            Self::InvalidPublication(_) => "conn_server.invalid_publication",
            Self::BelowFloor(_) => "conn_server.below_floor",
            Self::FloorUnverified(_) => "conn_server.floor_unverified",
            Self::Failed(_) => "conn_server.pin_failed",
        }
    }

    /// Whether Hub simply has no verified, floor-satisfying Linux Conn Server release to offer, as
    /// opposed to a fault reading or signing one. The converge then carries no `conn_server`: existing
    /// Instances keep their installed Conn Server and a new Instance fails with
    /// `conn.conn_server_release_missing`.
    pub(crate) fn is_unavailable(&self) -> bool {
        matches!(
            self,
            Self::StorageUnconfigured
                | Self::NotPublished
                | Self::BelowFloor(_)
                | Self::FloorUnverified(_)
        )
    }
}

impl std::fmt::Display for ConnServerPinError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::StorageUnconfigured => f.write_str(
                "conn_server.storage_unconfigured: UpCloud S3 release artifact storage is not configured, so Hub has no verified Linux Conn Server release",
            ),
            Self::NotPublished => f.write_str(
                "conn_server.not_published: no Linux Conn Server release has been published to S3 yet",
            ),
            Self::InvalidPublication(revision) => write!(
                f,
                "conn_server.invalid_publication: active Linux Conn Server publication {revision} is invalid"
            ),
            Self::BelowFloor(commit) => f.write_str(&below_floor_message(commit)),
            Self::FloorUnverified(commit) => write!(
                f,
                "conn_server.floor_unverified: Linux Conn Server {commit} is not yet verified to be at or above the \
                 reader-capable Conn Server floor {CONN_SERVER_FLOOR_COMMIT}"
            ),
            Self::Failed(message) => write!(f, "conn_server.pin_failed: {message}"),
        }
    }
}

impl std::error::Error for ConnServerPinError {}

/// Returns the Linux architecture for a Linux agent node, or `None` for non-Linux / non-agent nodes.
pub(crate) fn linux_arch_for_node(node: &db::Node) -> Option<LinuxArchitecture> {
    (node.agent && node.platform == "linux").then(|| {
        if node.is_linux_arm64() {
            LinuxArchitecture::Aarch64
        } else {
            LinuxArchitecture::X86_64
        }
    })
}

pub(crate) const fn platform_for_linux_arch(arch: LinuxArchitecture) -> Platform {
    match arch {
        LinuxArchitecture::X86_64 => Platform::LinuxX86_64,
        LinuxArchitecture::Aarch64 => Platform::LinuxAarch64,
    }
}

/// Compare with the latest active Linux Conn Server publication dispatch will sign for `node`'s
/// architecture. Never falls back across architectures.
pub(crate) async fn conn_server_target(
    node: &db::Node,
) -> Result<Option<ConnServerIdentity>, String> {
    let Some(arch) = linux_arch_for_node(node) else {
        return Ok(None);
    };
    if !config::is_configured().await.map_err(|e| e.to_string())? {
        return Ok(None);
    }
    match selected_publication_for_arch(arch).await {
        Ok((_, identity)) => Ok(Some(identity)),
        Err(error) if error.is_unavailable() => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

async fn selected_publication_for_arch(
    arch: LinuxArchitecture,
) -> Result<(PublicationRecord, ConnServerIdentity), ConnServerPinError> {
    let record = config::latest_active_linux_conn_server_for_arch(arch)
        .await
        .map_err(|err| {
            ConnServerPinError::Failed(format!(
                "load active Linux {} Conn Server publication: {err}",
                arch.machine()
            ))
        })?
        .ok_or(ConnServerPinError::NotPublished)?;
    let identity = record
        .conn_server_identity()
        .ok_or_else(|| ConnServerPinError::InvalidPublication(record.revision.clone()))?;
    Ok((record, identity))
}

/// Mints a fresh ephemeral 35-minute SigV4 presigned GET [`ConnServerPin`] for the latest active
/// S3-published Linux x86_64 Conn Server release.
///
/// Returns [`ConnServerPinError::StorageUnconfigured`] when UpCloud S3 storage is not configured and
/// [`ConnServerPinError::NotPublished`] when no active release is retained in S3 yet. The active
/// commit must be at or above [`CONN_SERVER_FLOOR_COMMIT`] by commit ancestry:
/// [`ConnServerPinError::BelowFloor`] when it predates the floor, [`ConnServerPinError::FloorUnverified`]
/// when its ancestry cannot be verified right now.
///
/// Called strictly at `node.converge` dispatch time so raw SigV4 query signatures are NEVER stored
/// in SQLite (`operations`, `operation_steps`, `activities`) or emitted in logs.
#[cfg(test)]
#[allow(dead_code)]
pub(crate) async fn mint_active_conn_server_pin(
    github_api: &str,
) -> Result<ConnServerPin, ConnServerPinError> {
    mint_active_conn_server_pin_for_arch(LinuxArchitecture::X86_64, github_api).await
}

/// Mints a fresh ephemeral 35-minute SigV4 presigned GET [`ConnServerPin`] for `node`'s Linux
/// architecture, never falling back across architectures.
pub(crate) async fn mint_active_conn_server_pin_for_node(
    node: &db::Node,
    github_api: &str,
) -> Result<ConnServerPin, ConnServerPinError> {
    let arch = linux_arch_for_node(node).ok_or(ConnServerPinError::NotPublished)?;
    mint_active_conn_server_pin_for_arch(arch, github_api).await
}

/// Mints a fresh ephemeral 35-minute SigV4 presigned GET [`ConnServerPin`] for `arch`.
pub(crate) async fn mint_active_conn_server_pin_for_arch(
    arch: LinuxArchitecture,
    github_api: &str,
) -> Result<ConnServerPin, ConnServerPinError> {
    mint_active_conn_server_pin_for_arch_at(arch, Utc::now(), async |commit| {
        let release = super::service()
            .await
            .map_err(|err| format!("load Hub release service: {err}"))?;
        conn_server_meets_floor(github_api, &release, &commit).await
    })
    .await
}

#[cfg(test)]
pub(crate) async fn mint_active_conn_server_pin_at<F, Fut>(
    now: DateTime<Utc>,
    meets_floor: F,
) -> Result<ConnServerPin, ConnServerPinError>
where
    F: FnMut(String) -> Fut,
    Fut: Future<Output = Result<bool, String>>,
{
    mint_active_conn_server_pin_for_arch_at(LinuxArchitecture::X86_64, now, meets_floor).await
}

pub(crate) async fn mint_active_conn_server_pin_for_arch_at<F, Fut>(
    arch: LinuxArchitecture,
    now: DateTime<Utc>,
    mut meets_floor: F,
) -> Result<ConnServerPin, ConnServerPinError>
where
    F: FnMut(String) -> Fut,
    Fut: Future<Output = Result<bool, String>>,
{
    let cfg = config::load_config()
        .await
        .map_err(|err| ConnServerPinError::Failed(format!("load release artifact storage: {err}")))?
        .ok_or(ConnServerPinError::StorageUnconfigured)?;
    let (record, identity) = selected_publication_for_arch(arch).await?;
    match check_floor(&identity.commit, &mut meets_floor).await {
        Ok(true) => {}
        Ok(false) => return Err(ConnServerPinError::BelowFloor(identity.commit)),
        Err(err) => {
            tracing::warn!(
                arch = arch.machine(),
                commit = %identity.commit,
                %err,
                "could not verify Linux Conn Server against its floor"
            );
            return Err(ConnServerPinError::FloorUnverified(identity.commit));
        }
    }
    let http = http_client()
        .map_err(|err| ConnServerPinError::Failed(format!("build S3 client: {err}")))?;
    let presigned = cfg
        .s3(&http)
        .presign_get_at(&record.archive_key(), CONN_SERVER_PRESIGN_TTL_SECS, now)
        .map_err(|err| {
            ConnServerPinError::Failed(format!("presign Linux Conn Server archive: {err}"))
        })?;
    let pin = ConnServerPin {
        identity,
        url: presigned.into(),
    };
    pin.validate().map_err(|err| {
        ConnServerPinError::Failed(format!("invalid Linux Conn Server pin: {err}"))
    })?;
    Ok(pin)
}

async fn verify_conn_server_retained_owned(
    storage_cfg: &ReleaseStorageConfig,
    http: &reqwest::Client,
    record: PublicationRecord,
) -> Result<(), String> {
    verify_conn_server_retained(&storage_cfg.s3(http), &record).await
}

/// Confirms one retained Linux Conn Server publication is still fetchable from S3: its immutable
/// archive and `manifest.json` exist, and the archive has exactly the recorded byte count.
async fn verify_conn_server_retained(
    s3: &orbit_hub_core::release_storage::S3Client<'_>,
    record: &PublicationRecord,
) -> Result<(), String> {
    let archive_key = record.archive_key();
    match s3.head_object(&archive_key).await {
        Ok(Some(head)) if head.content_length == record.archive_bytes => {}
        Ok(Some(head)) => {
            return Err(format!(
                "retained Linux Conn Server archive {archive_key} has {} bytes, expected {}",
                head.content_length, record.archive_bytes
            ));
        }
        Ok(None) => {
            return Err(format!(
                "retained Linux Conn Server archive {archive_key} is missing from S3"
            ));
        }
        Err(err) => {
            return Err(format!(
                "check retained Linux Conn Server archive {archive_key}: {err}"
            ));
        }
    }
    let manifest_key = record.manifest_key();
    match s3.head_object(&manifest_key).await {
        Ok(Some(_)) => Ok(()),
        Ok(None) => Err(format!(
            "retained Linux Conn Server manifest {manifest_key} is missing from S3"
        )),
        Err(err) => Err(format!(
            "check retained Linux Conn Server manifest {manifest_key}: {err}"
        )),
    }
}

/// Sanity-checks a downloaded Linux Conn Server `.tar.gz` archive on Hub before S3 publication:
/// - non-empty and within [`MAX_CONN_SERVER_BYTES`],
/// - valid gzip + tar archive with `<= MAX_ARCHIVE_INSPECT_ENTRIES` entries and decompressed
///   stream `<= MAX_DECOMPRESSED_ARCHIVE_BYTES`,
/// - zero symlinks, hard links, device/FIFO entries, absolute paths, or `..` traversal,
/// - single safe top-level directory containing all required Conn Server files matching the agent's
///   `runtime::conn_server::REQUIRED_FILES` contract: static matching-architecture ELF executable
///   regular `conn-server`, regular `chrome.json`, `sdk-host/index.mjs`,
///   `sdk-host/drivers/claude.mjs`, and
///   `sdk-host/node_modules/@anthropic-ai/claude-agent-sdk/package.json`.
#[cfg(test)]
pub(crate) fn verify_conn_server_archive(path: &Path) -> Result<(), String> {
    verify_conn_server_archive_for_arch(path, LinuxArchitecture::X86_64)
}

pub(crate) fn verify_conn_server_archive_for_arch(
    path: &Path,
    arch: LinuxArchitecture,
) -> Result<(), String> {
    verify_conn_server_archive_with_limit(path, arch, MAX_DECOMPRESSED_ARCHIVE_BYTES)
}

fn expected_elf_machine(arch: LinuxArchitecture) -> (u16, &'static str) {
    match arch {
        LinuxArchitecture::X86_64 => (ELF_MACHINE_X86_64, "x86_64"),
        LinuxArchitecture::Aarch64 => (ELF_MACHINE_AARCH64, "aarch64"),
    }
}

/// Validates from a streaming reader that `conn-server` is a static 64-bit little-endian ELF
/// matching `arch` with no `PT_INTERP` program header.
fn verify_static_elf_reader<R: io::Read>(
    reader: &mut R,
    entry_size: u64,
    arch: LinuxArchitecture,
) -> Result<(), String> {
    let (expected_machine, expected_label) = expected_elf_machine(arch);
    if entry_size < 64 {
        return Err("Conn Server archive conn-server is not an ELF executable".into());
    }
    let mut header = [0u8; 64];
    reader
        .read_exact(&mut header)
        .map_err(|e| format!("read conn-server ELF header: {e}"))?;
    if header[0..4] != ELF_MAGIC {
        return Err("Conn Server archive conn-server is not an ELF executable".into());
    }
    if header[4] != ELF_CLASS_64 || header[5] != ELF_DATA_LSB {
        return Err("Conn Server archive conn-server is not a 64-bit little-endian ELF".into());
    }
    let e_type = u16::from_le_bytes([header[16], header[17]]);
    if e_type != ELF_TYPE_EXEC && e_type != ELF_TYPE_DYN {
        return Err(format!(
            "Conn Server archive conn-server ELF type {e_type} is not an executable"
        ));
    }
    let e_machine = u16::from_le_bytes([header[18], header[19]]);
    if e_machine != expected_machine {
        return Err(format!(
            "Conn Server archive conn-server ELF machine {e_machine} is not {expected_label}"
        ));
    }
    let e_phoff = u64::from_le_bytes([
        header[32], header[33], header[34], header[35], header[36], header[37], header[38],
        header[39],
    ]);
    let e_phentsize = u16::from_le_bytes([header[54], header[55]]);
    let e_phnum = u16::from_le_bytes([header[56], header[57]]);
    let Some(table_len_u64) = u64::from(e_phentsize).checked_mul(u64::from(e_phnum)) else {
        return Err(
            "Conn Server archive conn-server ELF program headers are missing or invalid".into(),
        );
    };
    let table_end = e_phoff.checked_add(table_len_u64);
    if e_phnum == 0
        || e_phentsize < 56
        || e_phoff < 64
        || table_len_u64 > MAX_ELF_PHDR_BYTES
        || table_end.is_none_or(|end| end > entry_size)
    {
        return Err(
            "Conn Server archive conn-server ELF program headers are missing or invalid".into(),
        );
    }
    let skip = e_phoff - 64;
    if skip > 0 {
        let skipped = io::copy(&mut reader.by_ref().take(skip), &mut io::sink())
            .map_err(|e| format!("skip to conn-server ELF program headers: {e}"))?;
        if skipped != skip {
            return Err("Conn Server archive conn-server ELF program headers are truncated".into());
        }
    }
    let table_len = usize::try_from(table_len_u64).map_err(|_| {
        "Conn Server archive conn-server ELF program headers are too large".to_owned()
    })?;
    let mut phdrs = vec![0u8; table_len];
    reader
        .read_exact(&mut phdrs)
        .map_err(|e| format!("read conn-server ELF program headers: {e}"))?;
    let stride = usize::from(e_phentsize);
    for i in 0..usize::from(e_phnum) {
        let off = i * stride;
        let p_type =
            u32::from_le_bytes([phdrs[off], phdrs[off + 1], phdrs[off + 2], phdrs[off + 3]]);
        if p_type == ELF_PT_INTERP {
            return Err(
                "Conn Server archive conn-server is dynamically linked (names a program interpreter)"
                    .into(),
            );
        }
    }
    Ok(())
}

fn verify_conn_server_archive_with_limit(
    path: &Path,
    arch: LinuxArchitecture,
    max_decompressed: u64,
) -> Result<(), String> {
    let meta = fs::metadata(path).map_err(|e| format!("stat Conn Server archive: {e}"))?;
    if meta.len() == 0 || meta.len() > MAX_CONN_SERVER_BYTES {
        return Err(format!(
            "Conn Server archive size {} is outside 1..={MAX_CONN_SERVER_BYTES}",
            meta.len()
        ));
    }

    let file = io::BufReader::new(
        fs::File::open(path).map_err(|e| format!("open Conn Server archive: {e}"))?,
    );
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
        .map_err(|e| format!("read Conn Server tar archive: {e}"))?
        .enumerate()
    {
        if count >= MAX_ARCHIVE_INSPECT_ENTRIES {
            return Err(format!(
                "Conn Server archive exceeds {MAX_ARCHIVE_INSPECT_ENTRIES} entries"
            ));
        }
        let mut entry = entry.map_err(|e| format!("read Conn Server tar entry: {e}"))?;
        let kind = entry.header().entry_type();
        if kind == tar::EntryType::XGlobalHeader {
            continue;
        }
        if kind.is_symlink() || kind.is_hard_link() {
            return Err("Conn Server archive contains forbidden link entry".into());
        }
        if !matches!(
            kind,
            tar::EntryType::Regular | tar::EntryType::Continuous | tar::EntryType::Directory
        ) {
            return Err(format!(
                "Conn Server archive contains unsupported entry type {kind:?}"
            ));
        }

        total_entry_bytes = total_entry_bytes.saturating_add(entry.size());
        if total_entry_bytes > max_decompressed {
            return Err(format!(
                "Conn Server archive decompressed content exceeds {max_decompressed} bytes"
            ));
        }

        let entry_path = entry
            .path()
            .map_err(|e| format!("invalid Conn Server tar entry path: {e}"))?
            .into_owned();
        let mut parts: Vec<&str> = Vec::new();
        for component in entry_path.components() {
            match component {
                Component::Normal(part) => {
                    let s = part.to_str().ok_or_else(|| {
                        "Conn Server archive entry path is not valid UTF-8".to_owned()
                    })?;
                    if s.is_empty()
                        || s == "."
                        || s == ".."
                        || s.contains(['/', '\\'])
                        || s.bytes().any(|b| b == 0 || b.is_ascii_control())
                    {
                        return Err(format!(
                            "Conn Server archive contains invalid path segment {s:?}"
                        ));
                    }
                    parts.push(s);
                }
                Component::CurDir => {}
                Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                    return Err(
                        "Conn Server archive contains path traversal or absolute entry".into(),
                    );
                }
            }
        }

        let Some(&first) = parts.first() else {
            if kind == tar::EntryType::Directory {
                continue;
            }
            return Err("Conn Server archive contains unnamed non-directory entry".into());
        };
        if parts.len() == 1 && kind != tar::EntryType::Directory {
            return Err(format!(
                "Conn Server archive top-level entry {first:?} is not a directory"
            ));
        }

        match &top_dir {
            None => top_dir = Some(first.to_owned()),
            Some(existing) if existing == first => {}
            Some(existing) => {
                return Err(format!(
                    "Conn Server archive has multiple top-level directories ({existing} and {first})"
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
                    return Err(
                        "Conn Server archive conn-server must be a non-empty executable".into(),
                    );
                }
                verify_static_elf_reader(&mut entry, size, arch)?;
                has_conn_server = true;
            } else if rel == ["chrome.json"] {
                if size == 0 {
                    return Err("Conn Server archive chrome.json is empty".into());
                }
                has_chrome_json = true;
            } else if rel == ["sdk-host", "index.mjs"] {
                if size == 0 {
                    return Err("Conn Server archive sdk-host/index.mjs is empty".into());
                }
                has_sdk_host_index = true;
            } else if rel == ["sdk-host", "drivers", "claude.mjs"] {
                if size == 0 {
                    return Err("Conn Server archive sdk-host/drivers/claude.mjs is empty".into());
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
                        "Conn Server archive sdk-host/node_modules/@anthropic-ai/claude-agent-sdk/package.json is empty"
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
        .map_err(|e| format!("finish reading Conn Server gzip stream: {e}"))?;
    if bounded.limit() == 0 {
        return Err(format!(
            "Conn Server archive decompressed stream exceeds {max_decompressed} bytes"
        ));
    }

    if top_dir.is_none() {
        return Err("Conn Server archive is empty".into());
    }
    if !has_conn_server {
        return Err("Conn Server archive is missing executable conn-server".into());
    }
    if !has_chrome_json {
        return Err("Conn Server archive is missing chrome.json".into());
    }
    if !has_sdk_host_index {
        return Err("Conn Server archive is missing sdk-host/index.mjs".into());
    }
    if !has_sdk_host_claude {
        return Err("Conn Server archive is missing sdk-host/drivers/claude.mjs".into());
    }
    if !has_sdk_host_pkg {
        return Err(
            "Conn Server archive is missing sdk-host/node_modules/@anthropic-ai/claude-agent-sdk/package.json"
                .into(),
        );
    }
    Ok(())
}

/// Verified local Linux Conn Server archive ready for immutable UpCloud S3 publication.
pub(crate) struct VerifiedConnServerArchive {
    pub commit: String,
    pub filename: String,
    pub path: PathBuf,
    pub sha256: String,
    pub bytes: u64,
}

/// Summary returned by one Linux Conn Server discovery + mirror + rollout pass.
#[derive(Debug, Default)]
pub(crate) struct ReconcileReport {
    pub mirrored_commit: Option<String>,
    pub active_commit: Option<String>,
    pub admitted_operations: Vec<(String, Uuid)>,
    pub skipped_converged: Vec<String>,
    pub skipped_busy: Vec<String>,
    pub skipped_offline: Vec<String>,
    pub skipped_backoff: Vec<String>,
    /// Nodes whose host runs the active Conn Server while a running Instance's Conn Server still
    /// waits for an idle restart onto it.
    pub deferred: Vec<String>,
    /// Nodes whose fresh report cannot show the Conn Server (an unreadable install or an unknown state).
    pub skipped_unknown: Vec<String>,
    /// Where each eligible Linux node stands against the active Conn Server this pass.
    pub states: BTreeMap<String, ConnServerRollout>,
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

    /// Whether the active Conn Server has reached every eligible Linux node: each is verified
    /// current, with no running Instance deferred on an older Conn Server. A matching host digest alone
    /// never completes the rollout.
    pub fn complete(&self) -> bool {
        self.active_commit.is_some()
            && !self.promotion_refused
            && self
                .states
                .values()
                .all(|s| *s == ConnServerRollout::Current)
    }

    /// How many eligible nodes are in `state`.
    fn count(&self, state: ConnServerRollout) -> usize {
        self.states.values().filter(|s| **s == state).count()
    }
}

fn current_time(fixed_now: Option<DateTime<Utc>>) -> DateTime<Utc> {
    fixed_now.unwrap_or_else(Utc::now)
}

async fn reconcile_once(
    app_state: &AppState,
    release: &super::Service,
    backoff: &Mutex<RolloutBackoff>,
) -> ReconcileOutcome {
    match super::automation::state().await {
        Ok(state) if state.running() => {}
        Ok(_) => return ReconcileOutcome::Idle,
        Err(err) => {
            tracing::warn!(%err, "linux Conn Server sync: could not read release automation state");
            return ReconcileOutcome::Idle;
        }
    }

    let storage_cfg = match config::load_config().await {
        Ok(Some(cfg)) => cfg,
        Ok(None) => {
            tracing::debug!(
                "linux Conn Server sync skipped: UpCloud S3 release artifact storage is not configured"
            );
            return ReconcileOutcome::Idle;
        }
        Err(err) => {
            tracing::warn!(%err, "linux Conn Server sync: could not load release artifact storage config");
            return ReconcileOutcome::RetryAfter(SOURCE_ERROR_RETRY_DELAY);
        }
    };

    let http = match http_client() {
        Ok(client) => client,
        Err(err) => {
            tracing::warn!(%err, "linux Conn Server sync: could not build hardened S3 HTTP client");
            return ReconcileOutcome::RetryAfter(SOURCE_ERROR_RETRY_DELAY);
        }
    };

    let mut retry_after = None;
    for arch in [LinuxArchitecture::X86_64, LinuxArchitecture::Aarch64] {
        let platform = platform_for_linux_arch(arch);
        let report = reconcile_for_arch_with(
            app_state,
            arch,
            backoff,
            None,
            async |previous| {
                time::timeout(
                    CHECK_TIMEOUT,
                    release.source.newer_green_conn_server_for(
                        &app_state.github_api,
                        platform,
                        previous.as_deref(),
                    ),
                )
                .await
                .unwrap_or(Err(crate::github::GitHubError::Unavailable))
                .map_err(|err| err.to_string())
            },
            async |commit, staging_dir| {
                release
                    .source
                    .download(
                        &app_state.github_api,
                        Binary::ConnServer(platform),
                        &commit,
                        &staging_dir,
                    )
                    .await
                    .map_err(|err| err.to_string())
            },
            |verified| {
                publish_and_prune_linux_conn_server(
                    app_state,
                    arch,
                    &storage_cfg,
                    &http,
                    verified,
                    None,
                )
            },
            |record| verify_conn_server_retained_owned(&storage_cfg, &http, record),
            async |commit| conn_server_meets_floor(&app_state.github_api, release, &commit).await,
        )
        .await;

        if !report.errors.is_empty() {
            tracing::warn!(
                arch = arch.machine(),
                active_commit = ?report.active_commit,
                mirrored_commit = ?report.mirrored_commit,
                admitted = report.admitted_operations.len(),
                errors = ?report.errors,
                "linux Conn Server sync completed with non-fatal warnings"
            );
        } else if report.mirrored_commit.is_some()
            || !report.admitted_operations.is_empty()
            || !report.deferred.is_empty()
            || !report.skipped_unknown.is_empty()
        {
            tracing::info!(
                arch = arch.machine(),
                active_commit = ?report.active_commit,
                mirrored_commit = ?report.mirrored_commit,
                admitted = report.admitted_operations.len(),
                skipped_converged = report.skipped_converged.len(),
                skipped_busy = report.skipped_busy.len(),
                skipped_offline = report.skipped_offline.len(),
                current = report.count(ConnServerRollout::Current),
                deferred = report.count(ConnServerRollout::Deferred),
                missing = report.count(ConnServerRollout::Missing),
                outdated = report.count(ConnServerRollout::Outdated),
                failed = report.count(ConnServerRollout::Failed),
                unknown = report.count(ConnServerRollout::Unknown),
                rollout_complete = report.complete(),
                "linux Conn Server sync completed"
            );
        }

        if let ReconcileOutcome::RetryAfter(delay) = report.outcome() {
            merge_retry(&mut retry_after, delay);
        }
    }

    match retry_after {
        Some(delay) => ReconcileOutcome::RetryAfter(delay),
        None => ReconcileOutcome::Idle,
    }
}

async fn publish_and_prune_linux_conn_server(
    app_state: &AppState,
    arch: LinuxArchitecture,
    storage_cfg: &ReleaseStorageConfig,
    http: &reqwest::Client,
    verified: VerifiedConnServerArchive,
    fixed_now: Option<DateTime<Utc>>,
) -> Result<PublicationRecord, String> {
    let artifact_key = ArtifactKey::linux_conn_server_for_arch(arch);
    let platform = platform_for_linux_arch(arch);
    let s3 = storage_cfg.s3(http);
    let outcome = publish_artifact_with_options(
        &s3,
        &PublishRequest {
            artifact_key: artifact_key.clone(),
            revision: &verified.commit,
            archive_filename: &verified.filename,
            archive_path: &verified.path,
            expected_sha256: &verified.sha256,
            expected_bytes: verified.bytes,
            signing_operation_id: None,
            metadata: json!({
                "source": "builds-main",
                "platform": platform.as_str(),
                "commit": &verified.commit,
            }),
        },
        MULTIPART_CHUNK_BYTES,
        current_time(fixed_now),
    )
    .await
    .map_err(|err| format!("publish {} to S3: {err}", artifact_key.as_str()))?;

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
            artifact_keys: Some(vec![artifact_key.clone()]),
            newly_published: Some((artifact_key.clone(), verified.commit.clone())),
            now: current_time(fixed_now),
            node_states: Some(&app_state.node_states),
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
            arch = arch.machine(),
            commit = %verified.commit,
            pruned_s3_revisions,
            errors = ?prune_report.errors,
            "linux Conn Server S3 retention prune reported non-fatal warnings"
        );
    }

    record_sync_audit(
        &verified.commit,
        "succeeded",
        None,
        None,
        json!({
            "outcome": outcome_label,
            "platform": platform.as_str(),
            "archive_key": archive_key,
            "sha256": &verified.sha256,
            "bytes": verified.bytes,
            "pruned_s3_revisions": pruned_s3_revisions,
        }),
    )
    .await;

    Ok(record)
}

/// Core injectable discovery + verification + S3 mirror + scoped `app-dev` rollout pass for
/// Linux `x86_64`.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn reconcile_with<F1, F2, F3, F4, F5, Fut1, Fut2, Fut3, Fut4, Fut5>(
    app_state: &AppState,
    backoff: &Mutex<RolloutBackoff>,
    fixed_now: Option<DateTime<Utc>>,
    newer_conn_server: F1,
    download_conn_server: F2,
    publish_conn_server: F3,
    verify_retained: F4,
    meets_floor: F5,
) -> ReconcileReport
where
    F5: FnMut(String) -> Fut5,
    Fut5: Future<Output = Result<bool, String>>,
    F1: FnOnce(Option<String>) -> Fut1,
    Fut1: Future<Output = Result<Option<String>, String>>,
    F2: FnOnce(String, PathBuf) -> Fut2,
    Fut2: Future<Output = Result<Option<Download>, String>>,
    F3: FnMut(VerifiedConnServerArchive) -> Fut3,
    Fut3: Future<Output = Result<PublicationRecord, String>>,
    F4: FnMut(PublicationRecord) -> Fut4,
    Fut4: Future<Output = Result<(), String>>,
{
    reconcile_for_arch_with(
        app_state,
        LinuxArchitecture::X86_64,
        backoff,
        fixed_now,
        newer_conn_server,
        download_conn_server,
        publish_conn_server,
        verify_retained,
        meets_floor,
    )
    .await
}

/// Core injectable discovery + verification + S3 mirror + scoped `app-dev` rollout pass for `arch`.
///
/// Pass `fixed_now: None` in production so each stage (publish, prune, node freshness, backoff)
/// samples a fresh `Utc::now()`, or `Some(ts)` in deterministic tests.
///
/// Before promoting the active Linux Conn Server to any node of `arch`, `verify_retained` must
/// confirm that the selected release and every carried-forward retained release for `arch` are
/// fetchable from S3. Any unfetchable artifact refuses the promotion for this pass with a visible
/// error.
///
/// `meets_floor` answers whether a commit is [`CONN_SERVER_FLOOR_COMMIT`] or descends from it on
/// `main`. A discovered candidate below the floor is never mirrored, and an active publication
/// below the floor (a rollback past it) is never promoted: both are refused with
/// `conn_server.below_floor`.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn reconcile_for_arch_with<F1, F2, F3, F4, F5, Fut1, Fut2, Fut3, Fut4, Fut5>(
    app_state: &AppState,
    arch: LinuxArchitecture,
    backoff: &Mutex<RolloutBackoff>,
    fixed_now: Option<DateTime<Utc>>,
    newer_conn_server: F1,
    download_conn_server: F2,
    mut publish_conn_server: F3,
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
    F3: FnMut(VerifiedConnServerArchive) -> Fut3,
    Fut3: Future<Output = Result<PublicationRecord, String>>,
    F4: FnMut(PublicationRecord) -> Fut4,
    Fut4: Future<Output = Result<(), String>>,
{
    let mut report = ReconcileReport::default();

    let mut active = match config::latest_active_linux_conn_server_for_arch(arch).await {
        Ok(record) => record,
        Err(err) => {
            report.errors.push(format!(
                "load active Linux {} Conn Server publication: {err}",
                arch.machine()
            ));
            merge_retry(&mut report.retry_after, SOURCE_ERROR_RETRY_DELAY);
            return report;
        }
    };

    // 1. Ask which Linux Conn Server to mirror (in production, the approved entry while it is not
    //    retained). A candidate below the reader-capable floor is never mirrored, so it can never
    //    become active.
    let previous_commit = active.as_ref().map(|r| r.revision.clone());
    let candidate = match newer_conn_server(previous_commit.clone()).await {
        Ok(Some(commit)) if previous_commit.as_deref() != Some(commit.as_str()) => {
            match check_floor(&commit, &mut meets_floor).await {
                Ok(true) => Some(commit),
                Ok(false) => {
                    let message = below_floor_message(&commit);
                    record_sync_audit(
                        &commit,
                        "failed",
                        Some("conn_server.below_floor"),
                        Some(&message),
                        json!({"stage": "mirror", "floor": CONN_SERVER_FLOOR_COMMIT}),
                    )
                    .await;
                    report.errors.push(message);
                    None
                }
                Err(err) => {
                    report.errors.push(format!(
                        "conn_server.floor_unverified: check Linux Conn Server {commit} against floor {CONN_SERVER_FLOOR_COMMIT}: {err}"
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
                .push(format!("inspect builds-main for Linux Conn Server: {err}"));
            merge_retry(&mut report.retry_after, SOURCE_ERROR_RETRY_DELAY);
            None
        }
    };
    if let Some(commit) = candidate {
        match mirror_candidate(
            arch,
            &commit,
            download_conn_server,
            &mut publish_conn_server,
        )
        .await
        {
            Ok(Some(record)) => {
                report.mirrored_commit = Some(commit);
                active = Some(record);
            }
            Ok(None) => {
                report.errors.push(format!(
                    "Conn Server archive for {commit} vanished before download"
                ));
                merge_retry(&mut report.retry_after, SOURCE_ERROR_RETRY_DELAY);
            }
            Err(err) => {
                record_sync_audit(
                    &commit,
                    "failed",
                    Some("conn_server.sync_failed"),
                    Some(&err),
                    json!({"stage": "mirror"}),
                )
                .await;
                report.errors.push(err);
                merge_retry(&mut report.retry_after, SOURCE_ERROR_RETRY_DELAY);
            }
        }
    }

    let Some(active) = active else {
        return report;
    };
    let Some(identity) = active.conn_server_identity() else {
        report.errors.push(format!(
            "active {} publication {} is invalid",
            active.artifact_key, active.revision
        ));
        return report;
    };
    report.active_commit = Some(identity.commit.clone());
    let target_digest = identity.digest();

    // 2. Refuse to promote, or roll back to, an active Linux Conn Server below the reader-capable
    //    floor: the floor is the commit identity [`CONN_SERVER_FLOOR_COMMIT`], never a version.
    match check_floor(&identity.commit, &mut meets_floor).await {
        Ok(true) => {}
        Ok(false) => {
            let message = below_floor_message(&identity.commit);
            record_sync_audit(
                &identity.commit,
                "failed",
                Some("conn_server.below_floor"),
                Some(&message),
                json!({"stage": "promote", "floor": CONN_SERVER_FLOOR_COMMIT}),
            )
            .await;
            report.errors.push(message);
            report.promotion_refused = true;
            return report;
        }
        Err(err) => {
            report.errors.push(format!(
                "conn_server.floor_unverified: refusing to promote Linux Conn Server {} until it is verified against floor {CONN_SERVER_FLOOR_COMMIT}: {err}",
                identity.commit
            ));
            report.promotion_refused = true;
            merge_retry(&mut report.retry_after, SOURCE_ERROR_RETRY_DELAY);
            return report;
        }
    }

    // 3. Refuse promotion unless the selected release and every carried-forward retained release
    //    for `arch` are still fetchable from S3, so no node is pointed at, or falls back to, a
    //    missing archive.
    let retained = match config::list_active_linux_conn_server_for_arch(arch).await {
        Ok(records) => records,
        Err(err) => {
            report.errors.push(format!(
                "list retained Linux Conn Server publications: {err}"
            ));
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
            "conn_server.retention_unverified: refusing to promote Linux Conn Server {}: {}",
            identity.commit,
            unfetchable.join("; ")
        );
        record_sync_audit(
            &identity.commit,
            "failed",
            Some("conn_server.retention_unverified"),
            Some(&message),
            json!({"stage": "promote", "unfetchable": unfetchable.len()}),
        )
        .await;
        report.errors.push(message);
        report.promotion_refused = true;
        merge_retry(&mut report.retry_after, SOURCE_ERROR_RETRY_DELAY);
        return report;
    }

    // 4. Share the publication and the node lock, but scope role work independently.
    let nodes = match db::list_nodes(None, i64::MAX as usize).await {
        Ok(nodes) => nodes,
        Err(err) => {
            report
                .errors
                .push(format!("list nodes for Linux Conn Server rollout: {err}"));
            merge_retry(&mut report.retry_after, SOURCE_ERROR_RETRY_DELAY);
            return report;
        }
    };

    for node in nodes {
        if linux_arch_for_node(&node) != Some(arch) {
            continue;
        }
        let app = node
            .roles
            .iter()
            .any(|r| r.role == "app-dev" && r.status != "removing");
        let online = app_state.presence.is_online(&node.name);
        let latest = app_state.node_states.latest(&node.name);
        let host = host_conn_server_rollout(&identity.sha256, latest.as_ref());
        if !app && host.is_none() {
            continue;
        }
        let observed = latest.filter(|_| online);
        let provider = observed.as_ref().is_some_and(host_provider_pending);
        let runtime = app.then(|| conn_server_rollout(&target_digest, observed.as_ref()));
        let conn_server = if !online {
            ConnServerRollout::Unknown
        } else {
            // An actionable difference on either side takes priority over a wait on the other.
            [runtime, host]
                .into_iter()
                .flatten()
                .find(|state| state.needs_converge())
                .or_else(|| {
                    [runtime, host]
                        .into_iter()
                        .flatten()
                        .find(|s| *s != ConnServerRollout::Current)
                })
                .unwrap_or(ConnServerRollout::Current)
        };
        report.states.insert(node.name.clone(), conn_server);
        match conn_server {
            // A pending provider reload has its own work flag and idle gate.
            // Keep the actual Conn Server state, including Unknown, for planning.
            _ if provider => {}
            ConnServerRollout::Current => {
                backoff
                    .lock()
                    .expect("Conn Server backoff lock")
                    .clear_node(&node.name);
                report.skipped_converged.push(node.name);
                continue;
            }
            // The host runs the active Conn Server; the Orbit Agent restarts each busy or unprobed
            // Conn Server on its own idle sweep, never on a converge, so Hub only watches.
            ConnServerRollout::Deferred => {
                backoff
                    .lock()
                    .expect("Conn Server backoff lock")
                    .clear_node(&node.name);
                report.deferred.push(node.name);
                merge_retry(&mut report.retry_after, OBSERVE_RETRY_DELAY);
                continue;
            }
            // A live report that cannot show the Conn Server gives a converge nothing to compare;
            // without one the converge below refreshes it, as before.
            ConnServerRollout::Unknown if observed.is_some() => {
                report.skipped_unknown.push(node.name);
                merge_retry(&mut report.retry_after, OBSERVE_RETRY_DELAY);
                continue;
            }
            ConnServerRollout::Unknown
            | ConnServerRollout::Missing
            | ConnServerRollout::Outdated
            | ConnServerRollout::Failed => {}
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
            let mut guard = backoff.lock().expect("Conn Server backoff lock");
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
                    // older pre-PR-#363 agent succeeded while ignoring the pin). Apply
                    // exponential backoff so Hub never spin-loops converging the node.
                    if op.status == Status::Succeeded {
                        tracing::debug!(
                            node = %node.name,
                            operation_id = %op.id,
                            commit = %identity.commit,
                            conn_server = conn_server.as_str(),
                            "Conn Server converge succeeded without making the node's Conn Server current; applying backoff"
                        );
                    }
                    let delay = backoff
                        .lock()
                        .expect("Conn Server backoff lock")
                        .record_failure(&node.name, &target_digest, current_time(fixed_now));
                    report.skipped_backoff.push(node.name);
                    merge_retry(&mut report.retry_after, delay);
                    continue;
                }
                Ok(None) => {
                    let delay = backoff
                        .lock()
                        .expect("Conn Server backoff lock")
                        .record_failure(&node.name, &target_digest, current_time(fixed_now));
                    report.skipped_backoff.push(node.name);
                    merge_retry(&mut report.retry_after, delay);
                    continue;
                }
                Err(err) => {
                    report.errors.push(format!(
                        "read previous Conn Server converge operation {op_id} for {}: {err}",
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
            .expect("Conn Server backoff lock")
            .next_retry_at(&node.name)
            && check_now < next_at
        {
            let wait = (next_at - check_now).to_std().unwrap_or(BUSY_RETRY_DELAY);
            report.skipped_backoff.push(node.name);
            merge_retry(&mut report.retry_after, wait);
            continue;
        }

        if app_state.locks.has_node_claim(node.id) {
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
                    "check running operations on {} for Conn Server rollout: {err}",
                    node.name
                ));
                merge_retry(&mut report.retry_after, SOURCE_ERROR_RETRY_DELAY);
                continue;
            }
        }

        let scope = if runtime.is_some_and(ConnServerRollout::needs_converge)
            || (app && observed.is_none())
        {
            vec!["app-dev".to_owned()]
        } else {
            Vec::new()
        };
        match crate::api::transaction(async || {
            crate::api::converge::admit_node(app_state, &node.name, Some(&scope), false).await
        })
        .await
        {
            Ok(admitted) => {
                let op_id = admitted.operation.id;
                backoff
                    .lock()
                    .expect("Conn Server backoff lock")
                    .record_admitted(&node.name, &target_digest, op_id);
                admitted.start(app_state);
                report.admitted_operations.push((node.name, op_id));
                // Admission precedes the receipt. Webhook mode has no periodic
                // pass to notice a deferral or failure on the last outdated node.
                merge_retry(&mut report.retry_after, BUSY_RETRY_DELAY);
            }
            Err(err) if err.status() == StatusCode::CONFLICT => {
                report.skipped_busy.push(node.name);
                merge_retry(&mut report.retry_after, BUSY_RETRY_DELAY);
            }
            Err(err) => {
                let delay = backoff
                    .lock()
                    .expect("Conn Server backoff lock")
                    .record_failure(&node.name, &target_digest, current_time(fixed_now));
                report.errors.push(format!(
                    "admit Conn Server converge for {}: {} ({})",
                    node.name, err.message, err.code
                ));
                merge_retry(&mut report.retry_after, delay);
            }
        }
    }

    report
}

async fn mirror_candidate<F2, F3, Fut2, Fut3>(
    arch: LinuxArchitecture,
    commit: &str,
    download_conn_server: F2,
    publish_conn_server: &mut F3,
) -> Result<Option<PublicationRecord>, String>
where
    F2: FnOnce(String, PathBuf) -> Fut2,
    Fut2: Future<Output = Result<Option<Download>, String>>,
    F3: FnMut(VerifiedConnServerArchive) -> Fut3,
    Fut3: Future<Output = Result<PublicationRecord, String>>,
{
    let staging = tempfile::Builder::new()
        .prefix("orbit-conn-server-sync-")
        .tempdir()
        .map_err(|err| format!("create private Conn Server staging dir: {err}"))?;
    let Some(download) =
        download_conn_server(commit.to_owned(), staging.path().to_path_buf()).await?
    else {
        return Ok(None);
    };

    let bytes = download
        .file
        .as_file()
        .metadata()
        .map_err(|err| format!("stat downloaded Conn Server tarball: {err}"))?
        .len();
    let identity = ConnServerIdentity {
        commit: commit.to_owned(),
        sha256: download.sha256.clone(),
        bytes,
    };
    identity
        .validate()
        .map_err(|err| format!("downloaded Conn Server identity invalid: {err}"))?;

    let archive_path = download.file.path().to_path_buf();
    tokio::task::spawn_blocking(move || verify_conn_server_archive_for_arch(&archive_path, arch))
        .await
        .map_err(|err| format!("Conn Server archive verify task panicked: {err}"))??;

    let filename = Binary::ConnServer(platform_for_linux_arch(arch)).asset(commit);
    let record = publish_conn_server(VerifiedConnServerArchive {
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
        target_type: Some("linux_conn_server_release".into()),
        target_id: Some(commit.to_owned()),
        operation_id: None,
        duration_ms: 0,
        properties,
        created_at: Utc::now(),
    })
    .await
    {
        tracing::debug!(%err, "failed to record linux Conn Server sync audit activity");
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::collections::BTreeMap;
    use std::io::Write as _;
    use std::sync::{Arc, Mutex as StdMutex};

    use chrono::{TimeDelta, Utc};
    use flate2::Compression as GzCompression;
    use flate2::write::GzEncoder;
    use laravel::Application;
    use orbit_hub_core::db;
    use orbit_hub_core::release_storage::{
        ArtifactKey,
        config::{self, NewPublication},
    };
    use orbit_proto::action;
    use orbit_proto::conn_server::{
        ConnServerInstall, ConnServerObservation, InstanceConnServer, InstanceConnServerState,
    };
    use orbit_proto::state::{NodeState, RoleState};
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

    fn minimal_static_elf(machine: u16, dynamic: bool) -> Vec<u8> {
        let phnum: u16 = if dynamic { 2 } else { 1 };
        let mut buf = vec![0u8; 64 + usize::from(phnum) * 56];
        buf[0..4].copy_from_slice(&ELF_MAGIC);
        buf[4] = ELF_CLASS_64;
        buf[5] = ELF_DATA_LSB;
        buf[6] = 1;
        buf[16..18].copy_from_slice(&ELF_TYPE_DYN.to_le_bytes());
        buf[18..20].copy_from_slice(&machine.to_le_bytes());
        buf[32..40].copy_from_slice(&64u64.to_le_bytes());
        buf[52..54].copy_from_slice(&64u16.to_le_bytes());
        buf[54..56].copy_from_slice(&56u16.to_le_bytes());
        buf[56..58].copy_from_slice(&phnum.to_le_bytes());
        buf[64..68].copy_from_slice(&1u32.to_le_bytes());
        if dynamic {
            buf[120..124].copy_from_slice(&ELF_PT_INTERP.to_le_bytes());
        }
        buf
    }

    fn valid_conn_server_download(dir: &Path) -> Download {
        valid_conn_server_download_for_arch(dir, LinuxArchitecture::X86_64)
    }

    fn valid_conn_server_download_for_arch(dir: &Path, arch: LinuxArchitecture) -> Download {
        let (top, machine) = match arch {
            LinuxArchitecture::X86_64 => ("conn-server-0.8.0-linux-x64", ELF_MACHINE_X86_64),
            LinuxArchitecture::Aarch64 => ("conn-server-0.8.0-linux-arm64", ELF_MACHINE_AARCH64),
        };
        let elf = minimal_static_elf(machine, false);
        build_tarball(dir, |b| {
            append_file(b, &format!("{top}/conn-server"), 0o755, &elf);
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

    pub(in crate::hub_release) async fn seed_s3_storage_config(endpoint: &str) {
        let access = db::encrypt("conn-server-test-access-key".to_owned())
            .await
            .expect("encrypt access");
        let secret = db::encrypt("conn-server-test-secret-key".to_owned())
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
        conn_server_digest: Option<String>,
        now: DateTime<Utc>,
    ) {
        record_node_observation(state, node, conn_server_digest, None, now);
    }

    fn record_node_observation(
        state: &crate::api::tests::TestState,
        node: &str,
        conn_server_digest: Option<String>,
        conn_server_observation: Option<ConnServerObservation>,
        now: DateTime<Utc>,
    ) {
        state.node_states.record(
            NodeState {
                provider_clis: None,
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
                devices: None,
                device_settings: None,
                remote_control_terminal: None,
                remote_control_terminal_digest: None,
                vm_templates: Vec::new(),
                database_sizes: None,
                running_vm_templates: Vec::new(),
                vm_template_clis: None,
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
                packages: Default::default(),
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
                development_mail: None,
                conn_server: conn_server_digest,
                conn_server_observation,
                bridge_address: None,
                apt_repositories: Default::default(),
                firewall: Some(orbit_proto::firewall::FirewallState {
                    mode: orbit_proto::firewall::PolicyMode::Enforce,
                    detected_mode: Some(orbit_proto::firewall::PolicyMode::Enforce),
                    transport_ports: Some(state.firewall_ports.transport()),
                    in_sync: Some(true),
                    unconfirmed: None,
                    emergency_open: None,
                    unsettled: Default::default(),
                    revoking: false,
                    ssh_ports: None,
                    boot: Some(orbit_proto::firewall::BootUnitState::Enabled.into()),
                    access: None,
                    switch: None,
                    retirement: None,
                    wireguard_listen_port: None,
                    applied: None,
                }),
                reserved: BTreeMap::new(),
            },
            now,
        );
    }

    #[test]
    fn verify_conn_server_archive_accepts_valid_and_rejects_malformed_archives() {
        let dir = tempfile::tempdir().unwrap();

        // Valid archive passes.
        let good = valid_conn_server_download(dir.path());
        assert_eq!(verify_conn_server_archive(good.file.path()), Ok(()));

        let valid_x64 = minimal_static_elf(ELF_MACHINE_X86_64, false);

        // Symlink inside archive is rejected.
        let symlink_dl = build_tarball(dir.path(), |b| {
            append_file(b, "top/conn-server", 0o755, &valid_x64);
            append_file(b, "top/chrome.json", 0o644, b"{}");
            append_file(b, "top/sdk-host/index.mjs", 0o644, b"ok");
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(tar::EntryType::Symlink);
            h.set_size(0);
            h.set_mode(0o777);
            b.append_link(&mut h, "top/evil", "/etc/passwd").unwrap();
        });
        assert!(
            verify_conn_server_archive(symlink_dl.file.path())
                .unwrap_err()
                .contains("forbidden link")
        );

        // Hard link is rejected.
        let hardlink_dl = build_tarball(dir.path(), |b| {
            append_file(b, "top/conn-server", 0o755, &valid_x64);
            append_file(b, "top/chrome.json", 0o644, b"{}");
            append_file(b, "top/sdk-host/index.mjs", 0o644, b"ok");
            let mut h = tar::Header::new_gnu();
            h.set_entry_type(tar::EntryType::Link);
            h.set_size(0);
            h.set_mode(0o644);
            b.append_link(&mut h, "top/hl", "top/chrome.json").unwrap();
        });
        assert!(
            verify_conn_server_archive(hardlink_dl.file.path())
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
            verify_conn_server_archive(traversal_dl.file.path())
                .unwrap_err()
                .contains("traversal")
        );

        // Multiple top-level dirs rejected.
        let multi_dl = build_tarball(dir.path(), |b| {
            append_file(b, "dir-a/conn-server", 0o755, &valid_x64);
            append_file(b, "dir-b/chrome.json", 0o644, b"{}");
            append_file(b, "dir-a/sdk-host/index.mjs", 0o644, b"ok");
        });
        assert!(
            verify_conn_server_archive(multi_dl.file.path())
                .unwrap_err()
                .contains("multiple top-level")
        );

        // Non-executable conn-server rejected.
        let non_exec_dl = build_tarball(dir.path(), |b| {
            append_file(b, "top/conn-server", 0o644, &valid_x64);
            append_file(b, "top/chrome.json", 0o644, b"{}");
            append_file(b, "top/sdk-host/index.mjs", 0o644, b"ok");
        });
        assert!(
            verify_conn_server_archive(non_exec_dl.file.path())
                .unwrap_err()
                .contains("executable")
        );

        // Missing sdk-host/index.mjs rejected.
        let missing_sdk = build_tarball(dir.path(), |b| {
            append_file(b, "top/conn-server", 0o755, &valid_x64);
            append_file(b, "top/chrome.json", 0o644, b"{}");
        });
        assert!(
            verify_conn_server_archive(missing_sdk.file.path())
                .unwrap_err()
                .contains("sdk-host/index.mjs")
        );

        // Missing sdk-host/drivers/claude.mjs rejected (parity with agent REQUIRED_FILES).
        let missing_claude = build_tarball(dir.path(), |b| {
            append_file(b, "top/conn-server", 0o755, &valid_x64);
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
            verify_conn_server_archive(missing_claude.file.path())
                .unwrap_err()
                .contains("sdk-host/drivers/claude.mjs")
        );

        // Missing claude-agent-sdk package.json rejected.
        let missing_pkg = build_tarball(dir.path(), |b| {
            append_file(b, "top/conn-server", 0o755, &valid_x64);
            append_file(b, "top/chrome.json", 0o644, b"{}");
            append_file(b, "top/sdk-host/index.mjs", 0o644, b"ok");
            append_file(b, "top/sdk-host/drivers/claude.mjs", 0o644, b"ok");
        });
        assert!(
            verify_conn_server_archive(missing_pkg.file.path())
                .unwrap_err()
                .contains("claude-agent-sdk/package.json")
        );

        // Decompression bomb exceeding bounded decompressed limit is rejected.
        let mut oversized_elf = valid_x64.clone();
        oversized_elf.resize(4096, 0);
        let bomb_dl = build_tarball(dir.path(), |b| {
            append_file(b, "top/conn-server", 0o755, &oversized_elf);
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
            verify_conn_server_archive_with_limit(
                bomb_dl.file.path(),
                LinuxArchitecture::X86_64,
                2048
            )
            .unwrap_err()
            .contains("exceeds")
        );

        // Corrupt non-gzip bytes rejected.
        let mut bad_gz = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
        bad_gz.write_all(b"not-a-gzip-archive").unwrap();
        assert!(verify_conn_server_archive(bad_gz.path()).is_err());

        // ARM64 archive verification accepts static aarch64 and refuses cross-arch / dynamic / non-ELF.
        let good_arm = valid_conn_server_download_for_arch(dir.path(), LinuxArchitecture::Aarch64);
        assert_eq!(
            verify_conn_server_archive_for_arch(good_arm.file.path(), LinuxArchitecture::Aarch64),
            Ok(())
        );
        // x86_64 archive rejected when verifying for ARM64, and vice versa.
        assert!(
            verify_conn_server_archive_for_arch(good.file.path(), LinuxArchitecture::Aarch64)
                .unwrap_err()
                .contains("not aarch64")
        );
        assert!(
            verify_conn_server_archive_for_arch(good_arm.file.path(), LinuxArchitecture::X86_64)
                .unwrap_err()
                .contains("not x86_64")
        );
        // Dynamically linked (PT_INTERP) binary is rejected.
        let dynamic_arm = build_tarball(dir.path(), |b| {
            append_file(
                b,
                "top/conn-server",
                0o755,
                &minimal_static_elf(ELF_MACHINE_AARCH64, true),
            );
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
            verify_conn_server_archive_for_arch(
                dynamic_arm.file.path(),
                LinuxArchitecture::Aarch64
            )
            .unwrap_err()
            .contains("dynamically linked")
        );
        // Non-ELF script is rejected.
        let script_arm = build_tarball(dir.path(), |b| {
            append_file(b, "top/conn-server", 0o755, b"#!/bin/sh\necho ok\n");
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
            verify_conn_server_archive_for_arch(script_arm.file.path(), LinuxArchitecture::Aarch64)
                .unwrap_err()
                .contains("not an ELF")
        );
    }

    fn with_conn_server_agent() -> Application {
        crate::app::testing_with(|state| {
            let agent = crate::bus::fake::Agent::new(|kind, params| match kind {
                action::NODE_CONVERGE => {
                    let conn_server_digest = params
                        .get("conn_server")
                        .and_then(|v| serde_json::from_value::<ConnServerPin>(v.clone()).ok())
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
                            "conn_server": conn_server_digest,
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

    fn with_failing_conn_server_agent() -> Application {
        crate::app::testing_with(|state| {
            let agent = crate::bus::fake::Agent::new(|kind, _| match kind {
                action::NODE_CONVERGE => Ok(json!({
                    "roles": {
                        "app-dev": {
                            "status": "failed",
                            "error_code": "conn_server.download_failed",
                            "error": "simulated Conn Server fetch error",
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

    #[laravel::test(app = with_conn_server_agent)]
    async fn reconcile_mirrors_verifies_triggers_scoped_app_dev_and_never_persists_presigned_url(
        app: Application,
    ) {
        let state = test_state(&app).await;
        let agent = state.bus.agent().expect("fake agent");
        let now = Utc::now();
        let commit = commit_sha(0x9a);

        // Unconfigured S3: mint_active_conn_server_pin reports the named unavailable outcome.
        assert_eq!(
            mint_active_conn_server_pin_at(now, async |_| Ok(true)).await,
            Err(ConnServerPinError::StorageUnconfigured)
        );

        // Configure S3 with a public UpCloud HTTPS endpoint (presign_get_at is pure local SigV4).
        seed_s3_storage_config("https://s3.nl-ams1.upcloudobjects.com").await;

        // Seed nodes covering every eligibility/skip case:
        // 1. dev-drifted: online Linux app-dev without Conn Server -> MUST be converged!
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
            .try_claim([orbit_hub_core::testing::node_lock("dev-busy").await])
            .expect("claim dev-busy");

        // Pre-compute the exact tarball identity so dev-converged can report it up front.
        let preview_dir = tempfile::tempdir().unwrap();
        let preview_dl = valid_conn_server_download(preview_dir.path());
        let expected_bytes = preview_dl.file.as_file().metadata().unwrap().len();
        let expected_sha256 = preview_dl.sha256.clone();
        let expected_identity = ConnServerIdentity {
            commit: commit.clone(),
            sha256: expected_sha256.clone(),
            bytes: expected_bytes,
        };
        let expected_digest = expected_identity.digest();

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
                Ok(Some(valid_conn_server_download(&staging_dir)))
            },
            |verified| async move {
                let paths = ArtifactKey::linux_conn_server()
                    .object_paths(&verified.commit, &verified.filename)
                    .expect("paths");
                config::record_publication(&NewPublication {
                    artifact_key: &ArtifactKey::linux_conn_server().as_str(),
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
        // and a freshly minted 35-minute SigV4 presigned `conn_server` pin!
        let runs = agent.runs();
        let converge_runs: Vec<_> = runs
            .iter()
            .filter(|r| r.kind == action::NODE_CONVERGE)
            .collect();
        assert_eq!(converge_runs.len(), 1, "{runs:?}");
        assert_eq!(converge_runs[0].node, "dev-drifted");
        assert_eq!(converge_runs[0].params["roles"], json!(["app-dev"]));
        assert_eq!(converge_runs[0].params["full"], json!(false));

        let sent_pin: ConnServerPin =
            serde_json::from_value(converge_runs[0].params["conn_server"].clone())
                .expect("Conn Server pin");
        assert_eq!(sent_pin.validate(), Ok(()));
        assert_eq!(sent_pin.identity, expected_identity);
        assert!(
            sent_pin.url.starts_with(&format!(
                "https://s3.nl-ams1.upcloudobjects.com/orbit-releases/linux/conn-server/{commit}/conn-server-{commit}-linux-x86_64.tar.gz?"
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

    #[laravel::test(app = with_failing_conn_server_agent)]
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

        // Seed active publication for commit_a.
        let filename_a = Binary::ConnServer(Platform::LinuxX86_64).asset(&commit_a);
        let paths_a = ArtifactKey::linux_conn_server()
            .object_paths(&commit_a, &filename_a)
            .unwrap();
        config::record_publication(&NewPublication {
            artifact_key: &ArtifactKey::linux_conn_server().as_str(),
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

        // Pass 4 when a brand new commit_b arrives: backoff resets immediately and admits!
        let filename_b = Binary::ConnServer(Platform::LinuxX86_64).asset(&commit_b);
        let paths_b = ArtifactKey::linux_conn_server()
            .object_paths(&commit_b, &filename_b)
            .unwrap();
        config::record_publication(&NewPublication {
            artifact_key: &ArtifactKey::linux_conn_server().as_str(),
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
        install: ConnServerInstall,
        active: &str,
        instances: &[(u64, InstanceConnServerState, &str)],
    ) -> ConnServerObservation {
        ConnServerObservation {
            host: None,
            problem: None,
            provider_cli_pending: false,
            install,
            active: Some(active.to_owned()),
            instances: instances
                .iter()
                .map(|(id, state, target)| {
                    (
                        *id,
                        InstanceConnServer {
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
        crate::app::testing_with(|state| {
            let busy = AtomicBool::new(true);
            let agent = crate::bus::fake::Agent::new_with_node(move |node, kind, params| {
                if kind == action::ROUTE_CADDY_CONVERGE {
                    return Ok(json!({"applied":true}));
                }
                assert_eq!(kind, action::NODE_CONVERGE);
                if node == "reload" && params["host_conn_server"] != true {
                    assert!(params.get("conn_server").is_none());
                    assert_eq!(params["provider_cli"], true);
                    assert_eq!(params["roles"], json!([]));
                    return Ok(
                        json!({"roles":{}, "provider_cli_problem":"conn.host_conn_server_busy",
                            "state":{"node":node,"observed_at":Utc::now(),"roles":{},"tools":{},"settings":"",
                                "conn_server_observation":{"install":"missing","provider_cli_pending":true,
                                    "host":{"active":"older","healthy":true,"outcome":"ready"}}}
                        }),
                    );
                }
                let pin: ConnServerPin =
                    serde_json::from_value(params["conn_server"].clone()).unwrap();
                assert_eq!(pin.validate(), Ok(()));
                assert_eq!(pin.identity.sha256, "8".repeat(64));
                assert_eq!(params["host_conn_server"], true);
                let roles = if node == "mixed" {
                    assert_eq!(params["roles"], json!(["app-dev"]));
                    json!({"app-dev":{"status":"converged"}})
                } else {
                    assert_eq!(params["roles"], json!([]));
                    json!({})
                };
                if node == "solo" || node == "reload" {
                    let deferred = node == "solo" && busy.swap(false, Ordering::SeqCst);
                    let active = if deferred {
                        "older"
                    } else {
                        &pin.identity.sha256
                    };
                    let outcome = if deferred { "deferred" } else { "ready" };
                    let mut receipt = json!({"roles":roles,"state":{
                        "node":node,"observed_at":Utc::now(),"roles":{},"tools":{},"settings":"",
                        "conn_server_observation":{"install":"missing",
                            "host":{"active":active,"healthy":true,"outcome":outcome}}
                    }});
                    if deferred {
                        receipt["host_conn_server_problem"] = json!("conn.host_conn_server_busy");
                    }
                    Ok(receipt)
                } else if node == "failed" {
                    Ok(
                        json!({"roles":roles,"host_conn_server_error":"conn.host_conn_server_restart_failed"}),
                    )
                } else {
                    Ok(
                        json!({"roles":roles,"host_conn_server_problem":"conn.host_conn_server_busy"}),
                    )
                }
            });
            state.bus = Arc::new(
                crate::bus::Bus::new(state.nats.clone(), &state.subject_prefix).with_agent(agent),
            );
        })
    }

    #[laravel::test(app = with_standalone_agent)]
    async fn host_conn_server_rollout_coordinator_retries_lone_busy_host_without_webhook(
        app: Application,
    ) {
        let state = test_state(&app).await;
        let agent = state.bus.agent().unwrap();
        let now = Utc::now();
        seed_s3_storage_config("https://s3.example.test").await;
        seed_conn_server_publication(&commit_sha(0x85), '8', 2048, now).await;
        insert_node_with_roles("solo", "linux", &[]).await;
        db::record_seal_key("solo", &agent.seal_key("solo"))
            .await
            .unwrap();
        crate::presence::test_seen("solo", "0.1.0", now)
            .await
            .unwrap();
        // A webhook arrives before the upgraded agent reports the running
        // host. No timer or reconnect follows the first idle pass.
        static COORD: OnceLock<ReconcileCoordinator> = OnceLock::new();
        let coord = COORD.get_or_init(ReconcileCoordinator::new);
        let mut app_state = (*state).clone();
        app_state.hooks.wake_conn_server_rollout = Some(|app_state| {
            Box::pin(async move {
                let latest = app_state.node_states.latest("solo").unwrap();
                assert!(
                    latest
                        .conn_server_observation
                        .unwrap()
                        .host
                        .unwrap()
                        .healthy
                );
                COORD.get().unwrap().try_enter();
            })
        });
        let report = |host: Value| -> NodeState {
            let mut observed = json!({
                "node":"solo","observed_at":now - TimeDelta::seconds(1),"roles":{},"tools":{},"settings":"",
                "conn_server_observation":{"install":"missing"}
            });
            if !host.is_null() {
                observed["conn_server_observation"]["host"] = host;
            }
            serde_json::from_value(observed).unwrap()
        };
        for host in [Value::Null, json!({"outcome":"inactive"})] {
            crate::presence::test_report(&app_state, report(host), now)
                .await
                .unwrap();
            assert_eq!(
                rollout_pass(&state, &coord.backoff, now).await.outcome(),
                ReconcileOutcome::Idle
            );
            assert!(!coord.in_flight.load(Ordering::Acquire));
        }
        let older = report(json!({"active":"older","healthy":true,"outcome":"ready"}));
        crate::presence::test_report(&app_state, older.clone(), now)
            .await
            .unwrap();
        assert!(coord.in_flight.load(Ordering::Acquire));
        crate::presence::test_report(&app_state, older, now)
            .await
            .unwrap();
        assert!(!coord.dirty.load(Ordering::Acquire));
        let clock = Mutex::new(now);
        let delays = Mutex::new(Vec::new());
        coord
            .run_loop(|| async {
                let at = *clock.lock().unwrap();
                let report = rollout_pass(&state, &coord.backoff, at).await;
                assert!(report.errors.is_empty(), "{:?}", report.errors);
                for (_, id) in &report.admitted_operations {
                    assert_eq!(
                        finished(&state, &id.to_string()).await["status"],
                        "succeeded"
                    );
                }
                match report.outcome() {
                    ReconcileOutcome::RetryAfter(delay) => {
                        // Advance the rollout clock by the requested delay without sleeping.
                        let mut delays = delays.lock().unwrap();
                        delays.push(delay);
                        assert!(delays.len() <= 3);
                        *clock.lock().unwrap() = at + TimeDelta::from_std(delay).unwrap();
                        ReconcileOutcome::RetryAfter(Duration::ZERO)
                    }
                    ReconcileOutcome::Idle => {
                        assert_eq!(report.skipped_converged, ["solo"]);
                        ReconcileOutcome::Idle
                    }
                }
            })
            .await;
        assert_eq!(
            delays.into_inner().unwrap(),
            [BUSY_RETRY_DELAY, BACKOFF_INITIAL, BUSY_RETRY_DELAY]
        );
        assert_eq!(
            agent
                .runs()
                .iter()
                .filter(|r| r.kind == action::NODE_CONVERGE)
                .count(),
            2
        );
        assert!(!coord.in_flight.load(Ordering::Acquire));
        let current = state.node_states.latest("solo").unwrap();
        state.node_states.record(current.clone(), Utc::now());
        crate::presence::test_report(&app_state, current, Utc::now())
            .await
            .unwrap();
        assert!(!coord.in_flight.load(Ordering::Acquire));
    }

    #[laravel::test(app = with_standalone_agent)]
    async fn host_conn_server_rollout_retries_pending_reload_before_host_adoption(
        app: Application,
    ) {
        let state = test_state(&app).await;
        let agent = state.bus.agent().unwrap();
        let now = Utc::now();
        seed_s3_storage_config("https://s3.example.test").await;
        seed_conn_server_publication(&commit_sha(0x86), '8', 2048, now).await;
        insert_node_with_roles("reload", "linux", &[]).await;
        db::record_seal_key("reload", &agent.seal_key("reload"))
            .await
            .unwrap();
        crate::presence::test_seen("reload", "0.1.0", now)
            .await
            .unwrap();
        state.node_states.record(serde_json::from_value(json!({
            "node":"reload","observed_at":now - TimeDelta::seconds(1),"roles":{},"tools":{},"settings":"",
            "conn_server_observation":{"install":"missing","provider_cli_pending":true,
                "host":{"active":"older","healthy":false,"outcome":"unknown"}}
        })).unwrap(), now);

        let backoff = Mutex::new(RolloutBackoff::default());
        let repair = rollout_pass(&state, &backoff, now).await;
        assert_eq!(repair.states["reload"], ConnServerRollout::Unknown);
        assert_eq!(repair.admitted_operations.len(), 1);
        let done = finished(&state, &repair.admitted_operations[0].1.to_string()).await;
        assert_eq!(
            done["result"]["nodes"]["reload"]["problems"],
            json!(["conn.host_conn_server_busy"])
        );
        let wait = rollout_pass(&state, &backoff, now).await;
        assert_eq!(wait.retry_after, Some(BACKOFF_INITIAL));
        let next = now + TimeDelta::from_std(BACKOFF_INITIAL).unwrap();
        let adopt = rollout_pass(&state, &backoff, next).await;
        assert_eq!(adopt.states["reload"], ConnServerRollout::Outdated);
        assert_eq!(adopt.admitted_operations.len(), 1);
        let done = finished(&state, &adopt.admitted_operations[0].1.to_string()).await;
        assert_eq!(done["status"], "succeeded");
        let current = rollout_pass(&state, &backoff, next).await;
        assert_eq!(current.skipped_converged, ["reload"]);
        assert_eq!(current.outcome(), ReconcileOutcome::Idle);
    }

    #[laravel::test(app = with_standalone_agent)]
    async fn host_conn_server_rollout_dispatches_one_pin_backs_off_and_stops_when_healthy(
        app: Application,
    ) {
        use orbit_proto::conn_server::{HostConnServerObservation, HostConnServerOutcome as H};
        let state = test_state(&app).await;
        let agent = state.bus.agent().unwrap();
        let now = Utc::now();
        seed_s3_storage_config("https://s3.example.test").await;
        let active = seed_conn_server_publication(&commit_sha(0x84), '8', 2048, now).await;
        let target = active.conn_server_identity().unwrap().digest();
        let report = |name: &str, id: &str, outcome, runtime: Option<String>| {
            let mut observed = observation(ConnServerInstall::Current, &active.archive_sha256, &[]);
            observed.host = Some(HostConnServerObservation {
                active: Some(id.to_owned()),
                healthy: true,
                outcome,
            });
            record_node_observation(&state, name, runtime, Some(observed), now);
        };
        for name in [
            "standalone",
            "mixed",
            "failed",
            "absent",
            "offline",
            "unknown",
            "other-os",
        ] {
            let roles = if name == "mixed" {
                &[("app-dev", "active")][..]
            } else {
                &[]
            };
            insert_node_with_roles(
                name,
                if name == "other-os" { "macos" } else { "linux" },
                roles,
            )
            .await;
            db::record_seal_key(name, &agent.seal_key(name))
                .await
                .unwrap();
            if name != "offline" {
                crate::presence::test_seen(name, "0.1.0", now)
                    .await
                    .unwrap();
            }
            if name == "absent" {
                record_node_state(&state, name, None, now);
            } else {
                report(
                    name,
                    "older",
                    if name == "unknown" {
                        H::Unknown
                    } else {
                        H::Ready
                    },
                    None,
                );
            }
        }
        let backoff = Mutex::new(RolloutBackoff::default());
        let first = rollout_pass(&state, &backoff, now).await;
        assert_eq!(first.skipped_offline, ["offline"]);
        assert_eq!(first.skipped_unknown, ["unknown"]);
        assert_eq!(first.admitted_operations.len(), 3, "{:?}", first.errors);
        for (name, id) in first.admitted_operations {
            let done = finished(&state, &id.to_string()).await;
            assert_eq!(
                done["status"],
                if name == "failed" {
                    "failed"
                } else {
                    "succeeded"
                }
            );
        }
        let orders = || {
            agent
                .runs()
                .into_iter()
                .filter(|r| r.kind == action::NODE_CONVERGE)
                .count()
        };
        assert_eq!(orders(), 3);
        report("mixed", "older", H::Deferred, Some(target.clone()));
        report("failed", "older", H::Failed, None);
        let retry = rollout_pass(&state, &backoff, now).await;
        assert_eq!(retry.skipped_backoff.len(), 3);
        assert!(retry.admitted_operations.is_empty());
        for name in ["mixed", "failed"] {
            report(name, &active.archive_sha256, H::Ready, Some(target.clone()));
        }
        let retry = rollout_pass(&state, &backoff, now + TimeDelta::minutes(2)).await;
        assert_eq!(retry.admitted_operations.len(), 1);
        assert_eq!(retry.admitted_operations[0].0, "standalone");
        let _ = finished(&state, &retry.admitted_operations[0].1.to_string()).await;
        report("standalone", &active.archive_sha256, H::Ready, None);
        assert!(
            rollout_pass(&state, &backoff, now + TimeDelta::minutes(3))
                .await
                .admitted_operations
                .is_empty()
        );
        assert_eq!(orders(), 4);
    }

    #[laravel::test(app = crate::app::testing)]
    async fn rollout_separates_conn_server_states_and_never_completes_while_instances_are_deferred(
        app: Application,
    ) {
        use orbit_hub_core::converge::ConnServerRollout as R;

        let state = test_state(&app).await;
        let now = Utc::now();
        let commit = commit_sha(0xa1);
        seed_s3_storage_config("https://s3.nl-ams1.upcloudobjects.com").await;
        let active = seed_conn_server_publication(&commit, '1', 2048, now).await;
        let target = active.conn_server_identity().unwrap().digest();
        let release = active.archive_sha256.clone();
        let older = "9".repeat(64);
        let older_digest = ConnServerIdentity {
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
        let current = |instances: &[(u64, InstanceConnServerState, &str)]| {
            Some(observation(ConnServerInstall::Current, &release, instances))
        };
        record_node_observation(
            &state,
            "dev-current",
            Some(target.clone()),
            current(&[(1, InstanceConnServerState::Current, &release)]),
            now,
        );
        // An older Orbit Agent: no observation, judged by its verified digest alone.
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
                (1, InstanceConnServerState::Current, &release),
                (2, InstanceConnServerState::DeferredBusy, &release),
            ]),
            now,
        );
        record_node_observation(
            &state,
            "dev-probe",
            Some(target.clone()),
            current(&[(3, InstanceConnServerState::DeferredProbeFailed, &release)]),
            now,
        );
        record_node_observation(
            &state,
            "dev-unavailable",
            Some(target.clone()),
            Some(observation(ConnServerInstall::Unavailable, &release, &[])),
            now,
        );
        record_node_observation(
            &state,
            "dev-missing",
            None,
            Some(ConnServerObservation {
                host: None,
                problem: None,
                provider_cli_pending: false,
                install: ConnServerInstall::Missing,
                active: None,
                instances: BTreeMap::new(),
            }),
            now,
        );
        // Desired/actual mismatch: the node verified and runs an older Conn Server.
        record_node_observation(
            &state,
            "dev-outdated",
            Some(older_digest),
            Some(observation(ConnServerInstall::Current, &older, &[])),
            now,
        );
        // The verified digest matches, but the host actually runs another release.
        record_node_observation(
            &state,
            "dev-mismatched",
            Some(target.clone()),
            Some(observation(ConnServerInstall::Mismatched, &older, &[])),
            now,
        );
        // The idle restart onto the active Conn Server failed.
        record_node_observation(
            &state,
            "dev-failed",
            Some(target.clone()),
            current(&[(4, InstanceConnServerState::Failed, &release)]),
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

        // Deferred recovery: the Orbit Agent's idle sweep restarts both Conn Servers.
        record_node_observation(
            &state,
            "dev-deferred",
            Some(target.clone()),
            current(&[
                (1, InstanceConnServerState::Current, &release),
                (2, InstanceConnServerState::Current, &release),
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

    /// An Orbit Agent whose converge installs the pinned Conn Server but whose idle restart of
    /// Instance 5's Conn Server keeps failing.
    fn with_failed_restart_conn_server_agent() -> Application {
        crate::app::testing_with(|state| {
            let agent = crate::bus::fake::Agent::new(|kind, params| match kind {
                action::NODE_CONVERGE => {
                    let identity = params
                        .get("conn_server")
                        .and_then(|v| serde_json::from_value::<ConnServerPin>(v.clone()).ok())
                        .map(|pin| pin.identity)
                        .expect("Conn Server pin");
                    Ok(json!({
                        "roles": {"app-dev": {"status": "converged"}},
                        "state": {
                            "node": "dev-restart",
                            "observed_at": Utc::now(),
                            "roles": {"app-dev": {"planned": "p", "applied": "p", "drift": []}},
                            "tools": {},
                            "settings": "s",
                            "role_settings": orbit_proto::RoleSettings::default().digest(),
                            "conn_server": identity.digest(),
                            "conn_server_observation": {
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

    #[laravel::test(app = with_failed_restart_conn_server_agent)]
    async fn rollout_backs_off_a_node_whose_instance_restart_keeps_failing(app: Application) {
        let state = test_state(&app).await;
        let agent = state.bus.agent().expect("fake agent");
        let now = Utc::now();
        let commit = commit_sha(0xc3);
        seed_s3_storage_config("https://s3.nl-ams1.upcloudobjects.com").await;
        let active = seed_conn_server_publication(&commit, '3', 2048, now).await;
        let target = active.conn_server_identity().unwrap().digest();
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
                ConnServerInstall::Current,
                &release,
                &[(5, InstanceConnServerState::Failed, &release)],
            )),
            now,
        );

        let backoff = Mutex::new(RolloutBackoff::default());
        let r1 = rollout_pass(&state, &backoff, now).await;
        assert_eq!(
            r1.states["dev-restart"],
            orbit_hub_core::converge::ConnServerRollout::Failed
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

    /// Records a retained Linux Conn Server publication for `commit`.
    pub(in crate::hub_release) fn seed_conn_server_publication(
        commit: &str,
        sha_char: char,
        bytes: u64,
        at: DateTime<Utc>,
    ) -> impl Future<Output = PublicationRecord> {
        let filename = Binary::ConnServer(Platform::LinuxX86_64).asset(commit);
        seed_publication(
            ArtifactKey::linux_conn_server(),
            filename,
            commit,
            sha_char,
            bytes,
            at,
        )
    }

    fn seed_publication(
        key: ArtifactKey,
        filename: String,
        commit: &str,
        sha_char: char,
        bytes: u64,
        at: DateTime<Utc>,
    ) -> impl Future<Output = PublicationRecord> {
        let commit = commit.to_owned();
        async move {
            let paths = key.object_paths(&commit, &filename).unwrap();
            config::record_publication(&NewPublication {
                artifact_key: &key.as_str(),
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
    async fn mint_active_conn_server_pin_errors_visibly_when_s3_unconfigured(_app: Application) {
        let now = Utc::now();

        // Even with a recorded publication, unconfigured storage is a named error, never `Ok(None)`.
        seed_conn_server_publication(&commit_sha(0x21), '3', 1024, now).await;
        let err = mint_active_conn_server_pin_at(now, async |_| Ok(true))
            .await
            .expect_err("unconfigured S3 storage must not mint a pin");
        assert_eq!(err, ConnServerPinError::StorageUnconfigured);
        assert_eq!(err.code(), "conn_server.storage_unconfigured");
        assert!(err.is_unavailable());
        assert!(
            err.to_string().contains("not configured"),
            "error must name the missing storage: {err}"
        );
    }

    #[laravel::test(app = crate::app::testing)]
    async fn mint_active_conn_server_pin_errors_visibly_when_nothing_is_published(
        _app: Application,
    ) {
        seed_s3_storage_config("https://s3.nl-ams1.upcloudobjects.com").await;
        let err = mint_active_conn_server_pin_at(Utc::now(), async |_| Ok(true))
            .await
            .expect_err("no publication must not mint a pin");
        assert_eq!(err, ConnServerPinError::NotPublished);
        assert_eq!(err.code(), "conn_server.not_published");
        assert!(err.is_unavailable());
    }

    #[laravel::test(app = crate::app::testing)]
    async fn mint_pins_latest_active_conn_server(_app: Application) {
        let now = Utc::now();
        let commit = commit_sha(0x23);
        seed_s3_storage_config("https://s3.nl-ams1.upcloudobjects.com").await;
        seed_conn_server_publication(&commit, '3', 1024, now).await;
        let pin = mint_active_conn_server_pin_at(now, async |_| Ok(true))
            .await
            .expect("Hub must pin latest active Conn Server publication");
        assert_eq!(pin.identity.commit, commit);
        assert_eq!(pin.identity.sha256, "3".repeat(64));
        assert_eq!(pin.identity.bytes, 1024);
    }

    #[laravel::test(app = crate::app::testing)]
    async fn mint_presigns_the_newest_release_under_its_own_storage_key(_app: Application) {
        let now = Utc::now();
        let (selected, other) = (commit_sha(0x24), commit_sha(0x25));
        seed_s3_storage_config("https://s3.nl-ams1.upcloudobjects.com").await;

        // A newer release under any other key is never selected, alone or beside the product's own.
        let key = ArtifactKey::linux("other-server").unwrap();
        seed_publication(key, "server.tar.gz".into(), &other, '4', 1024, now).await;
        let err = mint_active_conn_server_pin_at(now, async |_| Ok(true))
            .await
            .expect_err("no Conn Server publication");
        assert_eq!(err, ConnServerPinError::NotPublished);

        seed_conn_server_publication(&selected, '5', 2048, now - TimeDelta::hours(1)).await;
        let pin = mint_active_conn_server_pin_at(now, async |_| Ok(true))
            .await
            .expect("pin the linux/conn-server release");
        assert_eq!(pin.identity.commit, selected);
        assert!(pin.url.contains(&format!(
            "/linux/conn-server/{selected}/conn-server-{selected}-linux-x86_64.tar.gz?"
        )));
    }

    #[laravel::test(app = with_conn_server_agent)]
    async fn promote_refuses_unfetchable_retained_conn_server_artifact(app: Application) {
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

        seed_conn_server_publication(&carried, '4', 1024, now - TimeDelta::hours(1)).await;
        seed_conn_server_publication(&selected, '5', 2048, now).await;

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
                            "retained Linux Conn Server archive {} is missing from S3",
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
                .any(|e| e.starts_with("conn_server.retention_unverified") && e.contains(&carried)),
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
            "SELECT COUNT(*) FROM activities WHERE error_code = 'conn_server.retention_unverified'",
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
    async fn conn_server_floor_is_a_commit_identity_never_a_version() {
        // The floor is the reader-complete merge of PR #540, addressed by its full commit.
        assert_eq!(
            CONN_SERVER_FLOOR_COMMIT,
            "a89625ca6d5dfee7b1d223e574b3644ee67f89e4"
        );
        assert!(super::super::install::is_hex(CONN_SERVER_FLOOR_COMMIT, 40));

        // The floor commit itself satisfies the floor without asking GitHub.
        let mut never = async |_: String| -> Result<bool, String> {
            panic!("the floor commit needs no ancestry lookup")
        };
        assert_eq!(
            check_floor(CONN_SERVER_FLOOR_COMMIT, &mut never).await,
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
                ConnServerPinError::BelowFloor(below.clone()),
                "conn_server.below_floor",
            ),
            (
                ConnServerPinError::FloorUnverified(unknown.clone()),
                "conn_server.floor_unverified",
            ),
        ] {
            assert_eq!(err.code(), code);
            assert!(err.is_unavailable());
            let text = err.to_string();
            assert!(text.starts_with(code), "{text}");
            assert!(text.contains(CONN_SERVER_FLOOR_COMMIT), "{text}");
        }
    }

    #[laravel::test(app = crate::app::testing)]
    async fn mint_active_conn_server_pin_refuses_active_release_below_floor(_app: Application) {
        let now = Utc::now();
        seed_s3_storage_config("https://s3.nl-ams1.upcloudobjects.com").await;

        // Ancestry unavailable: no pin, and the verdict stays unknown for the next attempt.
        let unverified = commit_sha(0x61);
        seed_conn_server_publication(&unverified, '6', 1024, now - TimeDelta::hours(2)).await;
        let err = mint_active_conn_server_pin_at(now, async |_| Err("github unavailable".into()))
            .await
            .expect_err("an unverified commit must not be pinned");
        assert_eq!(err, ConnServerPinError::FloorUnverified(unverified.clone()));
        assert!(err.is_unavailable());

        // An active release below the floor (rolled back past it) is refused by name.
        let below = commit_sha(0x62);
        seed_conn_server_publication(&below, '7', 1024, now - TimeDelta::hours(1)).await;
        let err = mint_active_conn_server_pin_at(now, async |commit| {
            assert_eq!(commit, below);
            Ok(false)
        })
        .await
        .expect_err("a Conn Server below the floor must not be pinned");
        assert_eq!(err, ConnServerPinError::BelowFloor(below.clone()));
        assert_eq!(err.code(), "conn_server.below_floor");

        // A release at or above the floor is pinned.
        let above = commit_sha(0x63);
        seed_conn_server_publication(&above, '8', 1024, now).await;
        let pin = mint_active_conn_server_pin_at(now, async |_| Ok(true))
            .await
            .expect("a Conn Server at or above the floor is pinned");
        assert_eq!(pin.identity.commit, above);
    }

    #[laravel::test(app = with_conn_server_agent)]
    async fn reconcile_rejects_mirroring_or_rolling_back_below_conn_server_floor(app: Application) {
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
        seed_conn_server_publication(&floor_ok, '9', 1024, now - TimeDelta::hours(1)).await;
        seed_conn_server_publication(&rollback, 'a', 1024, now).await;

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
                report.errors.iter().any(
                    |e| e.starts_with("conn_server.below_floor") && e.contains(commit.as_str())
                ),
                "{:?}",
                report.errors
            );
        }
        assert!(
            agent.runs().iter().all(|r| r.kind != action::NODE_CONVERGE),
            "no converge may roll a node back below the floor"
        );
        let audited =
            db::sql("SELECT COUNT(*) FROM activities WHERE error_code = 'conn_server.below_floor'")
                .unwrap()
                .select_one()
                .await
                .unwrap()
                .expect("count row");
        let audited: i64 = audited.try_get(0).unwrap();
        assert_eq!(audited, 2);

        // The cached verdict keeps the converge path from pinning the rolled-back release.
        assert_eq!(
            mint_active_conn_server_pin_at(now, async |_: String| -> Result<bool, String> {
                panic!("verdict is cached")
            })
            .await,
            Err(ConnServerPinError::BelowFloor(rollback.clone()))
        );

        // An ancestry lookup failure refuses the promotion too, and retries.
        let unverified = commit_sha(0x74);
        seed_conn_server_publication(&unverified, 'b', 1024, now + TimeDelta::seconds(1)).await;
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
                .any(|e| e.starts_with("conn_server.floor_unverified") && e.contains(&unverified)),
            "{:?}",
            report.errors
        );
    }

    #[test]
    fn mint_active_conn_server_pin_url_is_never_leaked_in_debug() {
        let pin = ConnServerPin {
            identity: ConnServerIdentity {
                commit: commit_sha(0x11),
                sha256: "a".repeat(64),
                bytes: 1234,
            },
            url: "https://s3.nl-ams1.upcloudobjects.com/orbit-releases/linux/conn-server/a/file.tar.gz?X-Amz-Signature=topsecret123".into(),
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
        //    `try_enter` succeeds immediately instead of wedging until Hub restarts.
        assert!(coord.try_enter());
        let coord_for_panic = Arc::clone(&coord);
        let handle = tokio::spawn(async move {
            coord_for_panic
                .run_loop(|| async {
                    panic!("simulated panic in Conn Server reconcile");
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

    async fn insert_arm64_node_with_roles(name: &str, roles: &[(&str, &str)]) {
        insert_node_with_roles(name, "linux", roles).await;
        let settings = orbit_proto::role_settings::RoleSettings {
            linux_architecture: Some(LinuxArchitecture::Aarch64),
            ..orbit_proto::role_settings::RoleSettings::default()
        };
        let encoded = serde_json::to_string(&settings).expect("encode settings");
        db::sql("UPDATE nodes SET settings = ?1 WHERE name = ?2")
            .expect("sql")
            .bind(encoded)
            .bind(name)
            .update()
            .await
            .expect("update settings");
    }

    async fn seed_conn_server_publication_for_arch(
        arch: LinuxArchitecture,
        commit: &str,
        sha_fill: char,
        bytes: u64,
        published_at: DateTime<Utc>,
    ) -> PublicationRecord {
        let key = ArtifactKey::linux_conn_server_for_arch(arch);
        let filename = Binary::ConnServer(platform_for_linux_arch(arch)).asset(commit);
        let paths = key.object_paths(commit, &filename).expect("paths");
        let sha = sha_fill.to_string().repeat(64);
        config::record_publication(&NewPublication {
            artifact_key: &key.as_str(),
            revision: commit,
            s3_prefix: &paths.prefix,
            archive_filename: &filename,
            archive_sha256: &sha,
            archive_bytes: bytes,
            signing_operation_id: None,
            published_at,
        })
        .await
        .expect("record publication")
    }

    #[laravel::test(app = crate::app::testing)]
    async fn arm64_conn_server_never_falls_back_to_x86_and_rolls_out_per_architecture(
        app: Application,
    ) {
        let state = test_state(&app).await;
        let now = Utc::now();
        seed_s3_storage_config("https://s3.nl-ams1.upcloudobjects.com").await;

        insert_node_with_roles("dev-x64", "linux", &[("app-dev", "pending")]).await;
        insert_arm64_node_with_roles("dev-arm64", &[("app-dev", "pending")]).await;
        let x64_node = db::get_node("dev-x64").await.unwrap().unwrap();
        let arm_node = db::get_node("dev-arm64").await.unwrap().unwrap();
        assert!(!x64_node.is_linux_arm64());
        assert!(arm_node.is_linux_arm64());

        // Publish ONLY x86_64: ARM64 must see no target and refuse pin minting (no x86 fallback).
        let x64_commit = commit_sha(0x91);
        seed_conn_server_publication_for_arch(
            LinuxArchitecture::X86_64,
            &x64_commit,
            'a',
            2048,
            now,
        )
        .await;

        let x64_target = conn_server_target(&x64_node).await.unwrap().unwrap();
        assert_eq!(x64_target.commit, x64_commit);
        assert_eq!(conn_server_target(&arm_node).await.unwrap(), None);
        assert_eq!(
            mint_active_conn_server_pin_for_arch_at(LinuxArchitecture::Aarch64, now, async |_| Ok(
                true
            ))
            .await,
            Err(ConnServerPinError::NotPublished)
        );

        // Publish ARM64: each architecture gets its own commit and S3 key prefix.
        let arm_commit = commit_sha(0x92);
        seed_conn_server_publication_for_arch(
            LinuxArchitecture::Aarch64,
            &arm_commit,
            'b',
            4096,
            now + TimeDelta::seconds(1),
        )
        .await;

        let arm_target = conn_server_target(&arm_node).await.unwrap().unwrap();
        assert_eq!(arm_target.commit, arm_commit);
        let x64_pin =
            mint_active_conn_server_pin_for_arch_at(LinuxArchitecture::X86_64, now, async |_| {
                Ok(true)
            })
            .await
            .unwrap();
        let arm_pin =
            mint_active_conn_server_pin_for_arch_at(LinuxArchitecture::Aarch64, now, async |_| {
                Ok(true)
            })
            .await
            .unwrap();
        assert!(
            x64_pin.url.as_str().contains("/linux/conn-server/"),
            "{}",
            x64_pin.url.as_str()
        );
        assert!(
            arm_pin.url.as_str().contains("/linux/conn-server-aarch64/"),
            "{}",
            arm_pin.url.as_str()
        );
        assert_ne!(x64_pin.identity.commit, arm_pin.identity.commit);

        // Reconciling ARM64 only targets ARM64 nodes and never touches x86_64 nodes (and vice versa).
        crate::presence::test_seen("dev-x64", "0.1.0", now)
            .await
            .unwrap();
        crate::presence::test_seen("dev-arm64", "0.1.0", now)
            .await
            .unwrap();
        record_node_state(&state, "dev-x64", None, now);
        record_node_state(&state, "dev-arm64", None, now);
        let backoff = Mutex::new(RolloutBackoff::default());

        let arm_report = reconcile_for_arch_with(
            &state,
            LinuxArchitecture::Aarch64,
            &backoff,
            Some(now),
            async |_| Ok(None),
            async |_, _| unreachable!(),
            |_| async { unreachable!() },
            async |_| Ok(()),
            async |_| Ok(true),
        )
        .await;
        assert!(arm_report.errors.is_empty(), "{:?}", arm_report.errors);
        assert!(arm_report.admitted_operations.is_empty());
        assert_eq!(
            arm_report.active_commit.as_deref(),
            Some(arm_commit.as_str())
        );
        assert_eq!(
            arm_report.states,
            BTreeMap::from([("dev-arm64".to_owned(), ConnServerRollout::Missing)])
        );

        let x64_report = reconcile_for_arch_with(
            &state,
            LinuxArchitecture::X86_64,
            &backoff,
            Some(now),
            async |_| Ok(None),
            async |_, _| unreachable!(),
            |_| async { unreachable!() },
            async |_| Ok(()),
            async |_| Ok(true),
        )
        .await;
        assert!(x64_report.errors.is_empty(), "{:?}", x64_report.errors);
        assert!(x64_report.admitted_operations.is_empty());
        assert_eq!(
            x64_report.active_commit.as_deref(),
            Some(x64_commit.as_str())
        );
        assert_eq!(
            x64_report.states,
            BTreeMap::from([("dev-x64".to_owned(), ConnServerRollout::Missing)])
        );
    }
}
