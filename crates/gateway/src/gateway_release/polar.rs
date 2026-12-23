//! Hub-internal durable orchestration for automated Conn iOS Polar delivery on physical Mac `nick`.
//!
//! Invoked strictly from enabled, adopted, unpaused Gateway release automation when no Gateway
//! self-update or fleet rollout is active. Uses existing `operations`, `operation_steps`,
//! `operation_idempotency_keys`, and `activities` tables with zero new public endpoints or MCP
//! tools:
//!
//! - One durable logical release Operation per `auto:commander-ios-arm64:<commit>`.
//! - Agent retains unsigned/signed artifact bytes on `nick`; Hub sends typed sealed
//!   `macos.polar_release` orders (`phase = "prepare"` then `phase = "deliver"`) via
//!   `operations::send_order_receipt` with stable `step_order_id` names.
//! - Revalidates GitHub canonical `refs/heads/main` eligibility, non-supersession, automation
//!   gate, and fresh deployed `nick` agent readiness before dispatching `prepare` and before
//!   dispatching `deliver`.
//! - Releases the Polar lock between attempts during bounded offline/transient backoff, wakes on
//!   scheduled backoff timers and immediately when `nick` returns online or updates its agent.
//! - Keeps the exact same stable order ID on uncertain replay (timeout / restart / transport
//!   error); advances to a fresh numbered step (`prepare-<n>` / `deliver-<n>`) ONLY on a settled
//!   transient failure (`polar.unavailable`, `polar.busy`, `polar.session_unavailable`).
//! - Never silently re-signs or retries permanent failures, and never blocks or pauses Gateway
//!   or fleet release automation.

use std::fs::File;
use std::future::Future;
use std::io::Read as _;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use data_encoding::HEXLOWER;
use orbit_gateway_core::db::{
    self, Operation,
    activities::{self, NewActivity},
    idempotency::{self as idb, NewRecord},
    tools,
};
use orbit_gateway_core::locks::{Key, ResourceKind};
use orbit_gateway_core::macos_signing::{
    hub_caller, ios_delivery_node_hint, resolve_ios_delivery_node,
};
use orbit_gateway_core::objects::{self, Place};
use orbit_gateway_core::operations::{self, JobError, JobResult, Resumed, kinds};
use orbit_proto::action;
use orbit_proto::macos_signing::{ObjectKey, Sha256Hex, TRANSFER_TIMEOUT, is_valid_source_commit};
use orbit_proto::polar_release::{
    DeliveryStatus, MACOS_IOS_DELIVERY_CAPABILITY, MAX_UNSIGNED_ARCHIVE_BYTES,
    POLAR_CI_ARTIFACT_CAPABILITY, PolarObjectInput, PolarOrder, PolarReceipt, error_code,
    is_valid_marketing_version, release_id_for_commit,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::sync::{Notify, watch};
use uuid::Uuid;

use super::macos_signing::auto as macos_auto;
use crate::AppState;
use crate::github::GitHubError;
use crate::github::release::signing::{
    ArtifactDownloadError, DownloadedArtifactZip, PolarRevalidation, ProductDiscovery,
    SigningInspection, SigningProduct, SigningVerificationError, SigningWatermark,
    VerifiedCiSigningInput,
};

/// Audit command recorded in `activities` for Polar release automation events.
pub(crate) const AUDIT_COMMAND: &str = "gateway:auto-polar:reconcile";

/// Audit path recorded alongside [`AUDIT_COMMAND`].
const AUDIT_PATH: &str = "/api/v1/gateway/release-automation";

/// Bounded retry delay when GitHub Polar authorization inspection fails transiently under
/// webhook-driven release automation.
pub(crate) const INSPECT_RETRY_BACKOFF: Duration = Duration::from_secs(60);

/// Minimum coalescing cooldown after the last successful Polar iOS delivery (15 minutes).
///
/// First-ever installs (no prior succeeded `macos.polar_release` operation) skip this cooldown
/// and proceed after [`POLAR_BURST_DEBOUNCE`].
pub(crate) const POLAR_DELIVERY_COOLDOWN: Duration = Duration::from_secs(15 * 60);

/// Burst debounce window after first observing a brand-new verified Polar commit before starting
/// the heavy Xcode build on `nick` (2 minutes).
pub(crate) const POLAR_BURST_DEBOUNCE: Duration = Duration::from_secs(2 * 60);

/// Maximum cumulative burst-debounce wait before admitting the latest verified commit even under
/// continuous back-to-back merges (6 minutes).
pub(crate) const POLAR_BURST_DEBOUNCE_MAX_WAIT: Duration = Duration::from_secs(6 * 60);

/// Error code settled when a strictly newer verified Polar commit supersedes an open older one.
pub(crate) const ERROR_SUPERSEDED: &str = "polar.superseded";

/// Error code settled when `nick` returns a malformed or mismatched Polar receipt.
pub(crate) const ERROR_BAD_RECEIPT: &str = "polar.bad_receipt";

/// Step key recorded in `operation_steps` once `phase = "prepare"` succeeds.
const STEP_PREPARED: &str = "prepared";

/// Step key recorded in `operation_steps` once `phase = "deliver"` succeeds.
const STEP_DELIVERED: &str = "delivered";

/// Error code returned by `nick`'s `at_most_once` journal when an order started and the agent
/// restarted before storing a receipt.
const AGENT_INTERRUPTED_CODE: &str = orbit_gateway_core::operations::interrupt::CODE;

/// Step key bounding `deliver` worker-ledger recovery after an agent-reported
/// `operation.interrupted` receipt to at most one recovery probe.
const STEP_DELIVER_INTERRUPTED_RECOVERY: &str = "deliver-interrupted-recovery";

/// Local ZIP file header magic (`PK\x03\x04`).
const ZIP_LOCAL_HEADER_MAGIC: [u8; 4] = *b"PK\x03\x04";

/// Bounded timeout for deleting staged Polar input objects from `<prefix>-in-nick`.
const OBJECT_CLEANUP_TIMEOUT: Duration = Duration::from_secs(30);

/// Process-local wake signal so an open Polar release job in backoff rechecks immediately when
/// automation sees a newer commit or resumes.
static POLAR_WAKE: OnceLock<Arc<Notify>> = OnceLock::new();

pub(crate) fn polar_wake() -> &'static Arc<Notify> {
    POLAR_WAKE.get_or_init(|| Arc::new(Notify::new()))
}

/// Process-local burst-debounce tracker shared by background [`reconcile`] calls.
static POLAR_DEBOUNCE: OnceLock<Mutex<PolarDebounceState>> = OnceLock::new();

fn global_debounce_state() -> &'static Mutex<PolarDebounceState> {
    POLAR_DEBOUNCE.get_or_init(|| Mutex::new(PolarDebounceState::default()))
}

/// Coalescing timing controls for automated Polar iOS delivery admission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PolarDeliveryTiming {
    /// Minimum cooldown after the last successful Polar delivery before starting a newer build.
    pub cooldown: Duration,
    /// Burst debounce window after observing a brand-new verified Polar commit before starting
    /// the Xcode build on `nick`.
    pub burst_debounce: Duration,
    /// Upper bound on cumulative burst-debounce resets so continuous merges cannot starve Polar
    /// delivery forever.
    pub burst_debounce_max_wait: Duration,
}

impl Default for PolarDeliveryTiming {
    fn default() -> Self {
        Self {
            cooldown: POLAR_DELIVERY_COOLDOWN,
            burst_debounce: POLAR_BURST_DEBOUNCE,
            burst_debounce_max_wait: POLAR_BURST_DEBOUNCE_MAX_WAIT,
        }
    }
}

/// In-memory burst-debounce state tracking the current contiguous burst of un-admitted Polar commits.
#[derive(Debug, Default)]
pub(crate) struct PolarDebounceState {
    burst_started_at: Option<tokio::time::Instant>,
    pending_commit: Option<String>,
    commit_first_seen_at: Option<tokio::time::Instant>,
}

impl PolarDebounceState {
    /// Records observation of `commit` at `now` and returns the debounce deadline if admission
    /// should still wait for burst settling, or `None` once the debounce or max-wait cap elapsed.
    fn observe(
        &mut self,
        commit: &str,
        now: tokio::time::Instant,
        timing: PolarDeliveryTiming,
    ) -> Option<tokio::time::Instant> {
        if timing.burst_debounce.is_zero() {
            return None;
        }
        let burst_start = *self.burst_started_at.get_or_insert(now);
        let commit_seen = if self.pending_commit.as_deref() == Some(commit) {
            *self.commit_first_seen_at.get_or_insert(now)
        } else {
            self.pending_commit = Some(commit.to_owned());
            self.commit_first_seen_at = Some(now);
            now
        };
        let deadline = match (
            commit_seen.checked_add(timing.burst_debounce),
            burst_start.checked_add(timing.burst_debounce_max_wait),
        ) {
            (Some(c), Some(m)) => c.min(m),
            (Some(c), None) => c,
            (None, Some(m)) => m,
            (None, None) => return None,
        };
        (now < deadline).then_some(deadline)
    }

    fn clear(&mut self) {
        self.burst_started_at = None;
        self.pending_commit = None;
        self.commit_first_seen_at = None;
    }
}

/// Options controlling Polar reconciliation timing, test clocks, and explicit `force` bypass.
#[derive(Debug, Default)]
pub(crate) struct PolarReconcileOptions<'a> {
    pub timing: PolarDeliveryTiming,
    /// When `true`, bypasses both the 15-minute cooldown and 2-minute burst debounce immediately.
    pub force: bool,
    /// Fixed UTC clock for deterministic tests; `None` samples `Utc::now()`.
    pub now_utc: Option<DateTime<Utc>>,
    /// Fixed monotonic instant for deterministic tests; `None` samples `tokio::time::Instant::now()`.
    pub now_instant: Option<tokio::time::Instant>,
    /// Optional isolated burst-debounce tracker for deterministic tests; `None` uses the
    /// process-wide [`POLAR_DEBOUNCE`] tracker.
    pub debounce_state: Option<&'a Mutex<PolarDebounceState>>,
}

impl PolarReconcileOptions<'_> {
    fn current_utc(&self) -> DateTime<Utc> {
        self.now_utc.unwrap_or_else(Utc::now)
    }

    fn current_instant(&self) -> tokio::time::Instant {
        self.now_instant.unwrap_or_else(tokio::time::Instant::now)
    }
}

/// Exclusive in-process lock key held ONLY while an iOS delivery order is actively dispatched
/// to `node`.
///
/// Uses `ResourceKind::MacosSigning` scoped to `node`. Claimed atomically together with
/// [`polar_node_lock_key`] during active phase dispatch and released immediately between attempts
/// so `node` can update its agent between phases/retries without interrupting an in-flight build
/// or delivery.
#[must_use]
pub(crate) fn polar_lock_key(node: &str) -> Key {
    Key::new(ResourceKind::MacosSigning, node)
}

/// Exclusive `Node` lock key for `node` claimed atomically alongside [`polar_lock_key`] only
/// during active `prepare` / `deliver` dispatch so fleet `tool.update` never restarts the
/// delivery host's agent mid-phase while leaving unrelated fleet work unblocked.
#[must_use]
pub(crate) fn polar_node_lock_key(node: &str) -> Key {
    Key::new(ResourceKind::Node, node)
}

/// Canonical durable idempotency key for one logical Polar release (`auto:commander-ios-arm64:<commit>`).
#[must_use]
pub(crate) fn idempotency_key(source_commit: &str) -> String {
    format!("auto:commander-ios-arm64:{source_commit}")
}

/// Bounded backoff and retry limits for offline/transient Polar delivery waits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PolarBackoff {
    /// Initial delay after the first transient or offline wait.
    pub initial: Duration,
    /// Maximum capped delay between scheduled wake probes.
    pub max: Duration,
    /// Maximum settled transient attempts (`polar.unavailable`, `polar.busy`,
    /// `polar.session_unavailable`) permitted per phase before settling failed.
    pub max_transient_attempts: u32,
    /// Maximum consecutive uncertain transport/timeout replays per step before settling failed.
    pub max_uncertain_replays: u32,
}

impl Default for PolarBackoff {
    fn default() -> Self {
        Self {
            initial: Duration::from_secs(30),
            max: Duration::from_secs(15 * 60),
            max_transient_attempts: 288,
            max_uncertain_replays: 16,
        }
    }
}

impl PolarBackoff {
    /// Computes bounded exponential backoff delay for `wait_index` (`0` -> `initial`, doubling up
    /// to `max`).
    #[must_use]
    pub(crate) fn delay_for(self, wait_index: u32) -> Duration {
        let factor = 1_u32.checked_shl(wait_index.min(10)).unwrap_or(u32::MAX);
        self.initial.saturating_mul(factor).min(self.max)
    }
}

/// Typed durable Operation input stored in `operations.params` for `macos.polar_release`.
///
/// Contains only canonical CI provenance metadata and zero paths, secrets, or personal data.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PolarOperationInput {
    pub release_id: String,
    pub source_commit: String,
    pub ci_run_id: u64,
    pub ci_run_attempt: u32,
    pub ci_artifact_id: u64,
    pub idempotency_key: String,
    pub target_agent_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_node: Option<String>,
}

impl PolarOperationInput {
    pub(crate) fn from_candidate(
        candidate: &VerifiedCiSigningInput,
        target_agent_sha: Option<String>,
    ) -> Result<Self, String> {
        if candidate.product != Some(SigningProduct::CommanderIos) {
            return Err(format!(
                "expected SigningProduct::CommanderIos candidate, got {}",
                candidate.pipeline_id
            ));
        }
        let release_id = release_id_for_commit(&candidate.source_commit).ok_or_else(|| {
            "source_commit must be a 40-character lowercase hexadecimal Git SHA".to_owned()
        })?;
        let ci_run_id = u64::try_from(candidate.run_id)
            .ok()
            .filter(|&id| id > 0)
            .ok_or_else(|| "ci_run_id must be positive".to_owned())?;
        let ci_artifact_id = u64::try_from(candidate.artifact_id)
            .ok()
            .filter(|&id| id > 0)
            .ok_or_else(|| "ci_artifact_id must be positive".to_owned())?;
        let input = Self {
            release_id,
            source_commit: candidate.source_commit.clone(),
            ci_run_id,
            ci_run_attempt: candidate.run_attempt,
            ci_artifact_id,
            idempotency_key: idempotency_key(&candidate.source_commit),
            target_agent_sha,
            target_node: None,
        };
        input.validate()?;
        Ok(input)
    }

    pub(crate) fn validate(&self) -> Result<(), String> {
        if !is_valid_source_commit(&self.source_commit) {
            return Err(
                "source_commit must be a 40-character lowercase hexadecimal Git SHA".into(),
            );
        }
        let expected_release = format!("polar-{}", self.source_commit);
        if self.release_id != expected_release {
            return Err(format!(
                "release_id {:?} must match {expected_release:?}",
                self.release_id
            ));
        }
        if self.ci_run_id == 0 || self.ci_run_attempt == 0 || self.ci_artifact_id == 0 {
            return Err("ci_run_id, ci_run_attempt, and ci_artifact_id must be positive".into());
        }
        let expected_key = idempotency_key(&self.source_commit);
        if self.idempotency_key != expected_key {
            return Err(format!(
                "idempotency_key {:?} must match {expected_key:?}",
                self.idempotency_key
            ));
        }
        if let Some(sha) = self.target_agent_sha.as_deref()
            && !is_valid_source_commit(sha)
        {
            return Err("target_agent_sha must be a 40-character lowercase hex SHA".into());
        }
        Ok(())
    }
}

/// Durable summary of a validated `phase = "prepare"` receipt stored in `operation_steps`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PreparedStepRecord {
    release_id: String,
    source_commit: String,
    marketing_version: String,
    build_number: String,
    unsigned_sha256: Sha256Hex,
    evidence_sha256: Sha256Hex,
    unsigned_bytes: u64,
    attempt: u32,
}

/// Durable summary of a validated `phase = "deliver"` receipt stored in `operation_steps` and
/// returned as the settled `macos.polar_release` Operation result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DeliveredStepRecord {
    pub release_id: String,
    pub source_commit: String,
    pub ci_run_id: u64,
    pub ci_run_attempt: u32,
    pub marketing_version: String,
    pub build_number: String,
    pub unsigned_sha256: Sha256Hex,
    pub evidence_sha256: Sha256Hex,
    pub unsigned_bytes: u64,
    pub status: DeliveryStatus,
    pub signed_sha256: Option<Sha256Hex>,
    pub app_launched: bool,
    pub attempt: u32,
}

/// Readiness posture of physical macOS host `nick` before dispatching a Polar phase order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PolarHostReadiness {
    /// `nick` is registered, online, idle, and running the fresh deployed agent build.
    Ready,
    /// `nick` is not registered in this fleet.
    NotRegistered,
    /// `nick` is not a managed macOS agent node.
    HostRefused(String),
    /// `nick` is offline or has not yet reported its seal key.
    Offline(String),
    /// `nick` currently has an active node operation (e.g. `tool.update`).
    BusyNode,
    /// `nick` currently holds the scoped Polar lock.
    BusyPolar,
    /// `nick` is running an unmanaged or older `orbit-agent` build that must update first.
    AgentOutdated(String),
}

/// Checks whether the target physical macOS iOS delivery host is ready to receive a sealed
/// `macos.polar_release` order without racing an agent update or dispatching to an older build.
pub(crate) async fn check_polar_host_ready(
    gateway: &AppState,
    delivery_node: &str,
    expected_agent_sha: Option<&str>,
) -> db::Result<PolarHostReadiness> {
    let Some(node) = db::get_node(delivery_node).await? else {
        return Ok(PolarHostReadiness::NotRegistered);
    };
    if node.platform != "macos" || !node.agent {
        return Ok(PolarHostReadiness::HostRefused(format!(
            "approved iOS delivery host {delivery_node} is not a managed macOS agent node"
        )));
    }
    if node.seal_key.is_none() || !gateway.presence.is_online(delivery_node) {
        return Ok(PolarHostReadiness::Offline(format!(
            "iOS delivery host {delivery_node} is offline or unkeyed"
        )));
    }
    if gateway.locks.held(&polar_node_lock_key(delivery_node))
        || db::has_running_node_operation(delivery_node).await?
    {
        return Ok(PolarHostReadiness::BusyNode);
    }
    if gateway.locks.held(&polar_lock_key(delivery_node)) {
        return Ok(PolarHostReadiness::BusyPolar);
    }

    let heartbeat = gateway.presence.online_agent(delivery_node);
    let running_sha = heartbeat
        .as_ref()
        .and_then(|hb| hb.runtime_version.as_deref())
        .filter(|sha| is_valid_source_commit(sha));
    let tool = tools::find(delivery_node, tools::AGENT_MANAGER, tools::AGENT_PACKAGE).await?;

    let Some(running) = running_sha else {
        return Ok(PolarHostReadiness::AgentOutdated(format!(
            "waiting for {delivery_node} to report a deployed orbit-agent release runtime_version"
        )));
    };
    let Some(tool) = tool else {
        return Ok(PolarHostReadiness::AgentOutdated(format!(
            "waiting for {delivery_node} managed orbit-agent tool registration"
        )));
    };
    let tool_converged = tool.release.is_some()
        && tool.installed_version.as_deref() == Some(running)
        && tool.desired_version.as_deref() == Some(running);
    if !tool_converged {
        return Ok(PolarHostReadiness::AgentOutdated(format!(
            "waiting for {delivery_node} orbit-agent tool convergence (running={running}, installed={:?}, desired={:?})",
            tool.installed_version, tool.desired_version
        )));
    }
    if let Some(expected) = expected_agent_sha
        && running != expected
    {
        return Ok(PolarHostReadiness::AgentOutdated(format!(
            "waiting for {delivery_node} orbit-agent update to {expected} (running={running})"
        )));
    }
    let known = gateway.node_states.known_roles(delivery_node);
    if !known.supports(MACOS_IOS_DELIVERY_CAPABILITY)
        && !known.supports(POLAR_CI_ARTIFACT_CAPABILITY)
    {
        return Ok(PolarHostReadiness::AgentOutdated(format!(
            "waiting for {delivery_node} orbit-agent to advertise capability {MACOS_IOS_DELIVERY_CAPABILITY} or {POLAR_CI_ARTIFACT_CAPABILITY}"
        )));
    }

    Ok(PolarHostReadiness::Ready)
}

/// Returns the newest succeeded `macos.polar_release` `(source_commit, ci_run_id, ci_run_attempt)`
/// watermark so shared `inspect_signing_inputs_since` can stop scanning already-delivered history.
pub(crate) async fn settled_watermark() -> db::Result<Option<SigningWatermark>> {
    let row = db::sql(
        "SELECT json_extract(params, '$.source_commit'),
                json_extract(params, '$.ci_run_id'),
                json_extract(params, '$.ci_run_attempt')
         FROM operations
         WHERE kind = ?1 AND status = 'succeeded'
         ORDER BY rowid DESC LIMIT 1",
    )?
    .bind(kinds::MACOS_POLAR_RELEASE)
    .select_one()
    .await?;
    let Some(row) = row else {
        return Ok(None);
    };
    let commit: Option<String> = row.try_get(0)?;
    let run_id: Option<i64> = row.try_get(1)?;
    let run_attempt: Option<i64> = row.try_get(2)?;
    let (Some(source_commit), Some(run_id), Some(run_attempt)) = (commit, run_id, run_attempt)
    else {
        return Ok(None);
    };
    let Ok(run_attempt) = u32::try_from(run_attempt) else {
        return Ok(None);
    };
    if !is_valid_source_commit(&source_commit) || run_id <= 0 || run_attempt == 0 {
        return Ok(None);
    }
    Ok(Some(SigningWatermark {
        source_commit,
        run_id,
        run_attempt,
    }))
}

/// Outcome of one non-blocking Polar reconciliation pass inside `automation::tick`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PolarReconcileOutcome {
    /// Nothing needed starting, or candidate is already running/settled/ineligible.
    Idle,
    /// Admitted and started a durable background `macos.polar_release` Operation.
    Started(Uuid),
    /// GitHub inspection failed transiently or Polar delivery is deferred inside its coalescing
    /// cooldown/debounce window; recheck no later than `deadline`.
    RetryAfter(tokio::time::Instant),
}

/// Reconciles automated Conn iOS Polar delivery inside the enabled, adopted, unpaused release
/// automation loop without ever blocking Gateway releases, fleet rollouts, or `mini` signing.
///
/// Admits at most one durable `macos.polar_release` Operation per `auto:commander-ios-arm64:<commit>`
/// and spawns its background recovery/delivery loop. Pass `force = true` from explicit manual
/// flush helpers to bypass both the 15-minute post-delivery cooldown and 2-minute burst debounce.
pub(crate) async fn reconcile<G, GF>(
    gateway: &AppState,
    target_agent_sha: Option<&str>,
    inspection: &SigningInspection,
    force: bool,
    gate_open: G,
) -> db::Result<PolarReconcileOutcome>
where
    G: FnMut() -> GF + Send,
    GF: Future<Output = db::Result<bool>> + Send,
{
    reconcile_with_options(
        gateway,
        target_agent_sha,
        inspection,
        &PolarReconcileOptions {
            force,
            ..PolarReconcileOptions::default()
        },
        gate_open,
    )
    .await
}

/// Reconciles Polar delivery with injectable timing, clocks, and debounce state for deterministic
/// tests and manual flush overrides.
pub(crate) async fn reconcile_with_options<G, GF>(
    gateway: &AppState,
    target_agent_sha: Option<&str>,
    inspection: &SigningInspection,
    options: &PolarReconcileOptions<'_>,
    gate_open: G,
) -> db::Result<PolarReconcileOutcome>
where
    G: FnMut() -> GF + Send,
    GF: Future<Output = db::Result<bool>> + Send,
{
    Box::pin(reconcile_with_options_inner(
        gateway,
        target_agent_sha,
        inspection,
        options,
        gate_open,
    ))
    .await
}

async fn reconcile_with_options_inner<G, GF>(
    gateway: &AppState,
    target_agent_sha: Option<&str>,
    inspection: &SigningInspection,
    options: &PolarReconcileOptions<'_>,
    mut gate_open: G,
) -> db::Result<PolarReconcileOutcome>
where
    G: FnMut() -> GF + Send,
    GF: Future<Output = db::Result<bool>> + Send,
{
    if !gate_open().await? {
        return Ok(PolarReconcileOutcome::Idle);
    }

    let debounce: &Mutex<PolarDebounceState> = match options.debounce_state {
        Some(state) => state,
        None => global_debounce_state(),
    };
    let clear_debounce = || {
        let mut state = debounce.lock().unwrap_or_else(|e| e.into_inner());
        state.clear();
    };

    let candidate = match inspection.commander_ios() {
        ProductDiscovery::None => {
            clear_debounce();
            return Ok(PolarReconcileOutcome::Idle);
        }
        ProductDiscovery::Rejected(err) => {
            clear_debounce();
            let target_node = ios_delivery_node_hint(gateway);
            record_rejection_if_new(target_node.as_deref(), err).await?;
            return Ok(PolarReconcileOutcome::Idle);
        }
        ProductDiscovery::Candidate(candidate) => candidate,
    };

    let target_node_hint = ios_delivery_node_hint(gateway);
    let hub = match hub_caller(gateway).await {
        Ok(caller) => caller,
        Err(err) => {
            record_audit_if_new(
                target_node_hint.as_deref(),
                candidate,
                &idempotency_key(&candidate.source_commit),
                "failed",
                "failed",
                Some(err.code()),
                Some(&err.to_string()),
                None,
            )
            .await?;
            return Ok(PolarReconcileOutcome::Idle);
        }
    };

    let key = idempotency_key(&candidate.source_commit);
    if let Some(existing) =
        idb::find(&hub.idempotency_scope, action::MACOS_POLAR_RELEASE, &key).await?
    {
        clear_debounce();
        if let Some(op) = db::get_operation(existing.operation_id).await?
            && op.status.is_open()
        {
            polar_wake().notify_one();
        }
        return Ok(PolarReconcileOutcome::Idle);
    }

    if let Some(newer) =
        newer_or_equal_delivered_on_main(inspection, &candidate.source_commit).await?
    {
        clear_debounce();
        record_audit_if_new(
            target_node_hint.as_deref(),
            candidate,
            &key,
            "superseded",
            "succeeded",
            Some(ERROR_SUPERSEDED),
            Some(&format!(
                "skipping older Polar commit {} because {newer} was already delivered",
                candidate.source_commit
            )),
            None,
        )
        .await?;
        return Ok(PolarReconcileOutcome::Idle);
    }

    let delivery_node = match resolve_ios_delivery_node(gateway).await {
        Ok(node_name) => node_name,
        Err(msg) => {
            if msg.contains("multiple macOS nodes") || msg.contains("must be a managed macOS") {
                record_audit_if_new(
                    target_node_hint.as_deref(),
                    candidate,
                    &key,
                    "failed",
                    "failed",
                    Some(error_code::HOST_REFUSED),
                    Some(&msg),
                    None,
                )
                .await?;
            }
            return Ok(PolarReconcileOutcome::Idle);
        }
    };
    let Some(node) = db::get_node(&delivery_node).await? else {
        return Ok(PolarReconcileOutcome::Idle);
    };
    if node.platform != "macos" || !node.agent {
        record_audit_if_new(
            Some(delivery_node.as_str()),
            candidate,
            &key,
            "failed",
            "failed",
            Some(error_code::HOST_REFUSED),
            Some(&format!(
                "approved iOS delivery host {delivery_node} is not a managed macOS agent node"
            )),
            None,
        )
        .await?;
        return Ok(PolarReconcileOutcome::Idle);
    }

    let mut input =
        match PolarOperationInput::from_candidate(candidate, target_agent_sha.map(str::to_owned)) {
            Ok(input) => input,
            Err(msg) => {
                record_audit_if_new(
                    Some(delivery_node.as_str()),
                    candidate,
                    &key,
                    "failed",
                    "failed",
                    Some(error_code::VALIDATION_FAILED),
                    Some(&msg),
                    None,
                )
                .await?;
                return Ok(PolarReconcileOutcome::Idle);
            }
        };
    input.target_node = Some(delivery_node.clone());

    // If an older Polar operation is already open, wake it immediately so it revalidates and
    // yields cleanly before `deliver` rather than deferring the supersession signal.
    if open_polar_operation().await?.is_some() {
        polar_wake().notify_one();
        return Ok(PolarReconcileOutcome::Idle);
    }

    // Apply 15-minute post-delivery cooldown and 2-minute burst debounce (with max-wait cap)
    // unless `force` is set.
    if !options.force {
        let now_utc = options.current_utc();
        let now_instant = options.current_instant();
        let cooldown_wait =
            polar_cooldown_deadline(now_utc, now_instant, options.timing.cooldown).await?;
        let debounce_wait = {
            let mut state = debounce.lock().unwrap_or_else(|e| e.into_inner());
            state.observe(&candidate.source_commit, now_instant, options.timing)
        };
        let wait_until = match (cooldown_wait, debounce_wait) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        if let Some(deadline) = wait_until {
            tracing::debug!(
                commit = %candidate.source_commit,
                cooldown_active = cooldown_wait.is_some(),
                debounce_active = debounce_wait.is_some(),
                wait_secs = deadline.saturating_duration_since(now_instant).as_secs(),
                "deferring Polar iOS release inside coalescing cooldown/debounce window"
            );
            return Ok(PolarReconcileOutcome::RetryAfter(deadline));
        }
    }

    if !gate_open().await? {
        return Ok(PolarReconcileOutcome::Idle);
    }

    let input_json = serde_json::to_value(&input)
        .map_err(|err| laravel::Error::msg(format!("serialize PolarOperationInput: {err}")))?;
    let fingerprint = format!("polar:{}", candidate.source_commit);
    let admit_now = options.current_utc();

    let admitted = Box::pin(db::transaction(async |_| {
        if idb::find(&hub.idempotency_scope, action::MACOS_POLAR_RELEASE, &key)
            .await?
            .is_some()
        {
            return Ok(AdmissionOutcome::AlreadyExists);
        }
        if newer_or_equal_delivered_on_main(inspection, &candidate.source_commit)
            .await?
            .is_some()
        {
            return Ok(AdmissionOutcome::AlreadyExists);
        }
        if open_polar_operation().await?.is_some() {
            return Ok(AdmissionOutcome::OtherOpen);
        }

        let op = operations::record(&delivery_node, kinds::MACOS_POLAR_RELEASE, input_json).await?;
        idb::store(
            &NewRecord {
                caller: &hub.idempotency_scope,
                scope: action::MACOS_POLAR_RELEASE,
                key: &key,
                fingerprint: &fingerprint,
                secret_verifier: None,
                operation_id: op.id,
            },
            admit_now,
        )
        .await?;
        Ok(AdmissionOutcome::Admitted(Box::new(op)))
    }))
    .await?;

    match admitted {
        AdmissionOutcome::AlreadyExists => {
            clear_debounce();
            Ok(PolarReconcileOutcome::Idle)
        }
        AdmissionOutcome::OtherOpen => {
            // Wake the currently open older Polar operation so it revalidates and yields cleanly.
            polar_wake().notify_one();
            Ok(PolarReconcileOutcome::Idle)
        }
        AdmissionOutcome::Admitted(op) => {
            clear_debounce();
            let op = *op;
            let op_id = op.id;
            operations::run(gateway, op, move |state| {
                run_polar_operation_live(state, op_id, input)
            });
            Ok(PolarReconcileOutcome::Started(op_id))
        }
    }
}

enum AdmissionOutcome {
    Admitted(Box<Operation>),
    AlreadyExists,
    OtherOpen,
}

/// Resumes a running durable `macos.polar_release` Operation after a Gateway restart.
///
/// Called from `crates/gateway/src/operations.rs::resumable`. Holds no permanent lock across
/// backoff intervals; each phase dispatch claims [`polar_lock_key`] only while active.
pub(crate) fn resume(state: &AppState, op: &Operation) -> Option<Resumed> {
    if op.node.trim().is_empty() {
        return None;
    }
    let mut input: PolarOperationInput = serde_json::from_value(op.input.clone()).ok()?;
    input.validate().ok()?;
    if input.target_node.is_none() {
        input.target_node = Some(op.node.clone());
    }
    let state = state.clone();
    let op_id = op.id;
    let job: operations::Job = Box::pin(run_polar_operation_live(state, op_id, input));
    Some(Resumed::from(job))
}

/// Checks whether Gateway release automation is currently enabled, unpaused, and idle (no active
/// Gateway self-update or running fleet rollout).
pub(crate) async fn is_automation_open() -> db::Result<bool> {
    let row = db::sql("SELECT enabled, pause FROM gateway_release_automation WHERE id = 1")?
        .select_one()
        .await?;
    let Some(row) = row else {
        return Ok(false);
    };
    let enabled = row.try_get::<i64>(0)? != 0;
    let pause: Option<String> = row.try_get(1)?;
    if !enabled || pause.is_some() {
        return Ok(false);
    }
    if super::records::active().await? {
        return Ok(false);
    }
    let fleet_status: Option<String> =
        db::sql("SELECT json_extract(latest, '$.status') FROM gateway_fleet_rollout WHERE id = 1")?
            .select_one()
            .await?
            .map(|row| row.try_get::<Option<String>>(0))
            .transpose()?
            .flatten();
    Ok(fleet_status.as_deref() != Some("running"))
}

/// Live entry point for a `macos.polar_release` durable Operation (both fresh start and restart
/// recovery).
async fn run_polar_operation_live(
    gateway: AppState,
    operation_id: Uuid,
    input: PolarOperationInput,
) -> JobResult {
    let service = super::service().await.map_err(|err| {
        JobError::coded(
            error_code::UNAVAILABLE,
            format!("gateway release service unavailable: {err}"),
        )
    })?;
    let settings = service.settings.clone();
    let db_path = service.settings.database_path().to_path_buf();
    let source = service.source.clone();
    let api = gateway.github_api.clone();
    let source_for_download = service.source.clone();
    let api_for_download = gateway.github_api.clone();

    Box::pin(run_polar_operation(
        gateway,
        operation_id,
        input,
        PolarBackoff::default(),
        move || {
            let settings = settings.clone();
            async move { Ok(settings.current().is_ok() && is_automation_open().await?) }
        },
        move |commit, run_id, run_attempt, artifact_id| {
            let source = source.clone();
            let api = api.clone();
            async move {
                tokio::time::timeout(
                    crate::github::release::CHECK_TIMEOUT,
                    source.revalidate_commander_ios(
                        &api,
                        &commit,
                        run_id,
                        run_attempt,
                        artifact_id,
                    ),
                )
                .await
                .unwrap_or(Err(GitHubError::Unavailable))
            }
        },
        move |candidate: &VerifiedCiSigningInput| {
            let source = source_for_download.clone();
            let api = api_for_download.clone();
            let db_path = db_path.clone();
            let candidate = candidate.clone();
            async move {
                let staging_root = macos_auto::staging_storage_root(&db_path).map_err(|err| {
                    ArtifactDownloadError::Unavailable(format!(
                        "polar staging root unavailable: {err}"
                    ))
                })?;
                macos_auto::ensure_protected_private_dir(&staging_root).map_err(|err| {
                    ArtifactDownloadError::Unavailable(format!(
                        "polar staging directory unavailable: {err}"
                    ))
                })?;
                source
                    .download_signing_artifact_zip(&api, &candidate, &staging_root)
                    .await
            }
        },
    ))
    .await
}

/// Core durable two-phase Polar release state machine (`prepare` -> `deliver`).
///
/// Injectable `gate_open`, `revalidate`, `download_artifact`, and `backoff` allow deterministic
/// offline testing of gating, supersession, CI-artifact download/staging/cleanup, transient retry
/// with fresh numbered steps, uncertain replay with stable order IDs, restart recovery, and
/// permanent failure refusal.
pub(crate) async fn run_polar_operation<G, GF, R, RF, D, DF>(
    gateway: AppState,
    operation_id: Uuid,
    input: PolarOperationInput,
    backoff: PolarBackoff,
    gate_open: G,
    revalidate: R,
    download_artifact: D,
) -> JobResult
where
    G: FnMut() -> GF + Send,
    GF: Future<Output = db::Result<bool>> + Send,
    R: FnMut(String, u64, u32, u64) -> RF + Send,
    RF: Future<Output = crate::github::Result<PolarRevalidation>> + Send,
    D: FnMut(&VerifiedCiSigningInput) -> DF + Send,
    DF: Future<Output = Result<DownloadedArtifactZip, ArtifactDownloadError>> + Send,
{
    Box::pin(run_polar_operation_with_wake(
        gateway,
        operation_id,
        input,
        backoff,
        polar_wake(),
        gate_open,
        revalidate,
        download_artifact,
    ))
    .await
}

async fn resolve_operation_delivery_node(
    gateway: &AppState,
    operation_id: Uuid,
    input: &mut PolarOperationInput,
) -> Result<String, JobError> {
    if let Some(node) = input.target_node.clone()
        && !node.trim().is_empty()
    {
        return Ok(node);
    }
    match db::get_operation(operation_id).await {
        Ok(Some(op)) if !op.node.trim().is_empty() => {
            // Preserve the already-recorded target node (e.g., pre-Phase-1 operations or
            // operations recorded while the delivery Mac is offline before reporting
            // NodeState) so the normal readiness wait loop handles reconnects cleanly.
            input.target_node = Some(op.node.clone());
            Ok(op.node)
        }
        Ok(_) => match resolve_ios_delivery_node(gateway).await {
            Ok(node) => {
                input.target_node = Some(node.clone());
                Ok(node)
            }
            Err(msg) => {
                Err(fail_and_audit(operation_id, input, error_code::HOST_REFUSED, msg).await)
            }
        },
        Err(err) => Err(JobError::coded("polar.db_error", err.to_string())),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "injectable wake, gate, revalidation, and artifact download closures for deterministic tests"
)]
async fn run_polar_operation_with_wake<G, GF, R, RF, D, DF>(
    gateway: AppState,
    operation_id: Uuid,
    mut input: PolarOperationInput,
    backoff: PolarBackoff,
    wake: &Notify,
    mut gate_open: G,
    mut revalidate: R,
    mut download_artifact: D,
) -> JobResult
where
    G: FnMut() -> GF + Send,
    GF: Future<Output = db::Result<bool>> + Send,
    R: FnMut(String, u64, u32, u64) -> RF + Send,
    RF: Future<Output = crate::github::Result<PolarRevalidation>> + Send,
    D: FnMut(&VerifiedCiSigningInput) -> DF + Send,
    DF: Future<Output = Result<DownloadedArtifactZip, ArtifactDownloadError>> + Send,
{
    if let Err(msg) = input.validate() {
        return Err(JobError::coded(error_code::VALIDATION_FAILED, msg));
    }

    let delivery_node = Box::pin(resolve_operation_delivery_node(
        &gateway,
        operation_id,
        &mut input,
    ))
    .await?;

    // If `deliver` already completed before a crash right before `finish_operation`, replay it.
    if let Some(done) = operations::load_step(STEP_DELIVERED)
        .await
        .map_err(|err| JobError::coded("polar.db_error", err))?
    {
        return Ok(done);
    }

    let mut presence_rx = gateway.presence.changes();
    let mut ctx = PhaseContext {
        gateway: &gateway,
        operation_id,
        target_node: &delivery_node,
        input: &input,
        backoff,
        wake,
        presence_rx: &mut presence_rx,
        gate_open: &mut gate_open,
        revalidate: &mut revalidate,
        download_artifact: &mut download_artifact,
    };

    // Phase 1: Prepare (skipped cleanly on resume if `prepared` step is already recorded).
    let prepared = match operations::load_step(STEP_PREPARED)
        .await
        .map_err(|err| JobError::coded("polar.db_error", err))?
    {
        Some(value) => serde_json::from_value::<PreparedStepRecord>(value).map_err(|err| {
            JobError::coded(
                error_code::EVIDENCE_INVALID,
                format!("corrupt stored prepared step: {err}"),
            )
        })?,
        None => Box::pin(run_prepare_phase(&mut ctx)).await?,
    };

    // Phase 2: Deliver (always revalidates GitHub eligibility, non-supersession, automation gate,
    // and nick readiness before every dispatch).
    let delivered = Box::pin(run_deliver_phase(&mut ctx, &prepared)).await?;

    let result_value = serde_json::to_value(&delivered)
        .map_err(|err| JobError::coded(ERROR_BAD_RECEIPT, format!("encode Polar result: {err}")))?;
    operations::record_step(STEP_DELIVERED, &result_value)
        .await
        .map_err(|err| JobError::coded("polar.db_error", err))?;

    if let Err(err) = record_delivery_success(operation_id, &input, &delivered).await {
        tracing::warn!(%err, id = %operation_id, "record Polar delivery success activity");
    }

    Ok(result_value)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LockWatch {
    Ignore,
    Release,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WakePolicy {
    /// Waiting because the automation gate is closed (paused/disabled/rollout running):
    /// a wake rechecks `gate_open()` and returns promptly once the gate opens.
    GateClosed,
    /// Waiting out an active retry/readiness backoff deadline: a wake only revalidates
    /// supersession/ineligibility (settling promptly if superseded) and never bypasses
    /// the backoff timer to dispatch early.
    Backoff,
}

enum RevalidationOutcome {
    Eligible(Box<VerifiedCiSigningInput>),
    TransientGitHubError(GitHubError),
}

enum NickAcquire {
    Ready(orbit_gateway_core::locks::Claim),
    Retry { watch_locks: LockWatch },
}

struct PhaseContext<'a, G, R, D> {
    gateway: &'a AppState,
    operation_id: Uuid,
    target_node: &'a str,
    input: &'a PolarOperationInput,
    backoff: PolarBackoff,
    wake: &'a Notify,
    presence_rx: &'a mut watch::Receiver<u64>,
    gate_open: &'a mut G,
    revalidate: &'a mut R,
    download_artifact: &'a mut D,
}

struct ExtractedIosUnsignedZip {
    bytes: u64,
    sha256: Sha256Hex,
    payload: Vec<u8>,
}

struct PolarStagingCleanupGuard {
    state: AppState,
    node: String,
    object: Option<ObjectKey>,
}

impl PolarStagingCleanupGuard {
    fn disarm(&mut self) {
        self.object = None;
    }
}

impl Drop for PolarStagingCleanupGuard {
    fn drop(&mut self) {
        let Some(object) = self.object.take() else {
            return;
        };
        let state = self.state.clone();
        let node = self.node.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                delete_polar_object_bounded(&state, &node, object.as_str()).await;
            });
        }
    }
}

async fn delete_polar_object_bounded(state: &AppState, node: &str, name: &str) {
    if tokio::time::timeout(
        OBJECT_CLEANUP_TIMEOUT,
        objects::delete(state, Place::In(node), name),
    )
    .await
    .is_err()
    {
        tracing::warn!(
            object = name,
            timeout_secs = OBJECT_CLEANUP_TIMEOUT.as_secs(),
            "timed out deleting staged Polar input object; it will expire by bucket max_age"
        );
    }
}

fn polar_input_object_key(
    source_commit: &str,
    sha256: &Sha256Hex,
    attempt: u32,
) -> Result<ObjectKey, String> {
    let key = format!(
        "polar-in-{}-{}-a{attempt}",
        &source_commit[..12],
        &sha256.as_str()[..16]
    );
    ObjectKey::parse(&key).ok_or_else(|| format!("invalid Polar staging object key {key:?}"))
}

fn extract_commander_ios_unsigned_zip(
    outer_zip_path: &Path,
) -> Result<ExtractedIosUnsignedZip, String> {
    let file = File::open(outer_zip_path)
        .map_err(|err| format!("open downloaded outer iOS artifact ZIP: {err}"))?;
    let mut archive = zip::ZipArchive::new(file)
        .map_err(|err| format!("outer GitHub iOS artifact is not a valid ZIP: {err}"))?;
    if archive.len() != 1 {
        return Err(format!(
            "verified outer iOS artifact ZIP must contain exactly 1 entry, got {}",
            archive.len()
        ));
    }

    let entry = archive
        .by_index(0)
        .map_err(|err| format!("read outer iOS artifact ZIP entry: {err}"))?;
    let name = entry
        .name()
        .map_err(|err| format!("invalid outer iOS artifact ZIP entry name: {err}"))?
        .into_owned();
    if name.is_empty()
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
        || name == "."
        || name == ".."
        || entry.is_dir()
    {
        return Err(format!("unsafe outer iOS artifact ZIP entry name {name:?}"));
    }
    if let Some(mode) = entry.unix_mode() {
        let kind = mode & 0o170_000;
        if kind == 0o120_000 {
            return Err(format!(
                "refusing symlink entry {name:?} in outer iOS artifact ZIP"
            ));
        }
        if kind != 0 && kind != 0o100_000 {
            return Err(format!(
                "refusing non-regular entry {name:?} in outer iOS artifact ZIP"
            ));
        }
    }
    let version = name
        .strip_prefix("conn-")
        .and_then(|rest| rest.strip_suffix("-ios-arm64-unsigned.zip"))
        .ok_or_else(|| format!("unexpected file {name:?} in verified iOS signing artifact"))?;
    if !is_valid_marketing_version(version) {
        return Err(format!(
            "invalid iOS marketing version {version:?} in {name:?}"
        ));
    }

    let declared_size = entry.size();
    if declared_size == 0 || declared_size > MAX_UNSIGNED_ARCHIVE_BYTES {
        return Err(format!(
            "inner iOS unsigned ZIP {name:?} size {declared_size} must be within 1..={MAX_UNSIGNED_ARCHIVE_BYTES}"
        ));
    }
    let mut payload = Vec::with_capacity(declared_size.min(64 * 1024 * 1024) as usize);
    entry
        .take(MAX_UNSIGNED_ARCHIVE_BYTES + 1)
        .read_to_end(&mut payload)
        .map_err(|err| format!("extract inner iOS unsigned ZIP {name:?}: {err}"))?;
    let actual_bytes = payload.len() as u64;
    if actual_bytes == 0 || actual_bytes > MAX_UNSIGNED_ARCHIVE_BYTES {
        return Err(format!(
            "extracted inner iOS unsigned ZIP {name:?} size {actual_bytes} out of bounds"
        ));
    }
    if actual_bytes != declared_size {
        return Err(format!(
            "extracted inner iOS unsigned ZIP {name:?} size {actual_bytes} disagreed with ZIP header {declared_size}"
        ));
    }
    if !payload.starts_with(&ZIP_LOCAL_HEADER_MAGIC) {
        return Err(format!(
            "extracted inner iOS unsigned ZIP {name:?} is missing PK local ZIP header"
        ));
    }
    let sha_hex = HEXLOWER.encode(&Sha256::digest(&payload));
    let sha256 = Sha256Hex::parse(&sha_hex)
        .ok_or_else(|| "computed inner iOS unsigned ZIP SHA-256 invalid".to_owned())?;

    Ok(ExtractedIosUnsignedZip {
        bytes: actual_bytes,
        sha256,
        payload,
    })
}

async fn run_prepare_phase<G, GF, R, RF, D, DF>(
    ctx: &mut PhaseContext<'_, G, R, D>,
) -> Result<PreparedStepRecord, JobError>
where
    G: FnMut() -> GF + Send,
    GF: Future<Output = db::Result<bool>> + Send,
    R: FnMut(String, u64, u32, u64) -> RF + Send,
    RF: Future<Output = crate::github::Result<PolarRevalidation>> + Send,
    D: FnMut(&VerifiedCiSigningInput) -> DF + Send,
    DF: Future<Output = Result<DownloadedArtifactZip, ArtifactDownloadError>> + Send,
{
    let mut wait_index: u32 = 0;
    let mut uncertain_replays: u32 = 0;

    loop {
        let attempt = next_phase_attempt("prepare").await?;
        if attempt >= ctx.backoff.max_transient_attempts {
            return Err(fail_and_audit(
                ctx.operation_id,
                ctx.input,
                error_code::UNAVAILABLE,
                format!(
                    "Polar prepare exceeded maximum transient attempts ({})",
                    ctx.backoff.max_transient_attempts
                ),
            )
            .await);
        }

        let Some(candidate) = check_gate_and_eligibility(ctx, &mut wait_index).await? else {
            continue;
        };

        let claim = match acquire_nick_for_dispatch(
            ctx.gateway,
            ctx.operation_id,
            ctx.target_node,
            ctx.input,
        )
        .await?
        {
            NickAcquire::Ready(claim) => claim,
            NickAcquire::Retry { watch_locks } => {
                let delay = ctx.backoff.delay_for(wait_index);
                wait_index = wait_index.saturating_add(1);
                wait_for_retry_or_return(ctx, delay, watch_locks, WakePolicy::Backoff).await?;
                continue;
            }
        };

        let downloaded = match (ctx.download_artifact)(&candidate).await {
            Ok(downloaded) => downloaded,
            Err(ArtifactDownloadError::Unavailable(msg)) => {
                drop(claim);
                let delay = ctx.backoff.delay_for(wait_index);
                wait_index = wait_index.saturating_add(1);
                tracing::warn!(
                    id = %ctx.operation_id,
                    commit = %ctx.input.source_commit,
                    artifact_id = ctx.input.ci_artifact_id,
                    delay_secs = delay.as_secs(),
                    message = %msg,
                    "transient failure downloading verified CI iOS artifact; backing off"
                );
                let _ = record_operation_transient(
                    ctx.operation_id,
                    ctx.input,
                    error_code::UNAVAILABLE,
                    &msg,
                )
                .await;
                wait_for_retry_or_return(ctx, delay, LockWatch::Ignore, WakePolicy::Backoff)
                    .await?;
                continue;
            }
            Err(ArtifactDownloadError::Integrity { message, .. }) => {
                drop(claim);
                return Err(fail_and_audit(
                    ctx.operation_id,
                    ctx.input,
                    error_code::EVIDENCE_INVALID,
                    message,
                )
                .await);
            }
        };

        let outer_path = downloaded.file.path().to_path_buf();
        let extracted_res =
            tokio::task::spawn_blocking(move || extract_commander_ios_unsigned_zip(&outer_path))
                .await;
        drop(downloaded);
        let extracted = match extracted_res {
            Ok(Ok(extracted)) => extracted,
            Ok(Err(msg)) => {
                drop(claim);
                return Err(fail_and_audit(
                    ctx.operation_id,
                    ctx.input,
                    error_code::EVIDENCE_INVALID,
                    msg,
                )
                .await);
            }
            Err(err) => {
                drop(claim);
                return Err(fail_and_audit(
                    ctx.operation_id,
                    ctx.input,
                    error_code::PREPARE_FAILED,
                    format!("iOS artifact extraction worker failed: {err}"),
                )
                .await);
            }
        };

        let object_key =
            match polar_input_object_key(&ctx.input.source_commit, &extracted.sha256, attempt) {
                Ok(key) => key,
                Err(msg) => {
                    drop(claim);
                    return Err(fail_and_audit(
                        ctx.operation_id,
                        ctx.input,
                        error_code::VALIDATION_FAILED,
                        msg,
                    )
                    .await);
                }
            };

        let mut staging_guard = PolarStagingCleanupGuard {
            state: ctx.gateway.clone(),
            node: ctx.target_node.to_owned(),
            object: Some(object_key.clone()),
        };

        let mut cursor = std::io::Cursor::new(extracted.payload);
        let put_result = tokio::time::timeout(
            TRANSFER_TIMEOUT,
            objects::put_verified_for_node(
                ctx.gateway,
                ctx.target_node,
                object_key.as_str(),
                &mut cursor,
                MAX_UNSIGNED_ARCHIVE_BYTES,
            ),
        )
        .await;
        let written = match put_result {
            Ok(Ok(written)) => written,
            Ok(Err(msg)) => {
                delete_polar_object_bounded(ctx.gateway, ctx.target_node, object_key.as_str())
                    .await;
                staging_guard.disarm();
                drop(claim);
                let delay = ctx.backoff.delay_for(wait_index);
                wait_index = wait_index.saturating_add(1);
                tracing::warn!(
                    id = %ctx.operation_id,
                    commit = %ctx.input.source_commit,
                    delay_secs = delay.as_secs(),
                    message = %msg,
                    "transient failure staging CI iOS unsigned ZIP into delivery host object bucket; backing off"
                );
                let _ = record_operation_transient(
                    ctx.operation_id,
                    ctx.input,
                    error_code::UNAVAILABLE,
                    &msg,
                )
                .await;
                wait_for_retry_or_return(ctx, delay, LockWatch::Ignore, WakePolicy::Backoff)
                    .await?;
                continue;
            }
            Err(_) => {
                delete_polar_object_bounded(ctx.gateway, ctx.target_node, object_key.as_str())
                    .await;
                staging_guard.disarm();
                drop(claim);
                let msg = format!(
                    "timed out staging CI iOS unsigned ZIP into {} object bucket after {}s",
                    ctx.target_node,
                    TRANSFER_TIMEOUT.as_secs()
                );
                let delay = ctx.backoff.delay_for(wait_index);
                wait_index = wait_index.saturating_add(1);
                let _ = record_operation_transient(
                    ctx.operation_id,
                    ctx.input,
                    error_code::UNAVAILABLE,
                    &msg,
                )
                .await;
                wait_for_retry_or_return(ctx, delay, LockWatch::Ignore, WakePolicy::Backoff)
                    .await?;
                continue;
            }
        };

        if written.bytes != extracted.bytes || written.sha256 != extracted.sha256.as_str() {
            delete_polar_object_bounded(ctx.gateway, ctx.target_node, object_key.as_str()).await;
            staging_guard.disarm();
            drop(claim);
            return Err(fail_and_audit(
                ctx.operation_id,
                ctx.input,
                error_code::EVIDENCE_INVALID,
                format!(
                    "staged CI iOS unsigned ZIP digest/length mismatch (expected {} bytes {}, got {} bytes {})",
                    extracted.bytes,
                    extracted.sha256.as_str(),
                    written.bytes,
                    written.sha256
                ),
            )
            .await);
        }

        let order = PolarOrder::Prepare {
            release_id: ctx.input.release_id.clone(),
            source_commit: ctx.input.source_commit.clone(),
            ci_run_id: ctx.input.ci_run_id,
            ci_run_attempt: ctx.input.ci_run_attempt,
            ci_artifact_id: ctx.input.ci_artifact_id,
            input: PolarObjectInput {
                object: object_key.clone(),
                sha256: extracted.sha256,
                bytes: extracted.bytes,
            },
        };
        if let Err(msg) = order.validate() {
            delete_polar_object_bounded(ctx.gateway, ctx.target_node, object_key.as_str()).await;
            staging_guard.disarm();
            drop(claim);
            return Err(fail_and_audit(
                ctx.operation_id,
                ctx.input,
                error_code::VALIDATION_FAILED,
                msg,
            )
            .await);
        }

        let step_name = format!("prepare-{attempt}");
        let reply = send_polar_step(ctx.gateway, ctx.target_node, &step_name, &order).await;
        // Always delete the staged input object and release the Polar lock before any backoff,
        // audit, or next phase check.
        delete_polar_object_bounded(ctx.gateway, ctx.target_node, object_key.as_str()).await;
        staging_guard.disarm();
        drop(claim);

        match reply {
            Ok(action_result) if action_result.ok => {
                let receipt: PolarReceipt =
                    serde_json::from_value(action_result.output).map_err(|err| {
                        JobError::coded(
                            ERROR_BAD_RECEIPT,
                            format!("malformed Polar prepare receipt: {err}"),
                        )
                    })?;
                if let Err(msg) = receipt.validate_against(&order) {
                    return Err(fail_and_audit(
                        ctx.operation_id,
                        ctx.input,
                        ERROR_BAD_RECEIPT,
                        msg,
                    )
                    .await);
                }
                let PolarReceipt::Prepared {
                    release_id,
                    source_commit,
                    marketing_version,
                    build_number,
                    unsigned_sha256,
                    evidence_sha256,
                    unsigned_bytes,
                } = receipt
                else {
                    return Err(fail_and_audit(
                        ctx.operation_id,
                        ctx.input,
                        ERROR_BAD_RECEIPT,
                        "expected prepared receipt for prepare order".into(),
                    )
                    .await);
                };

                let record = PreparedStepRecord {
                    release_id,
                    source_commit,
                    marketing_version,
                    build_number,
                    unsigned_sha256,
                    evidence_sha256,
                    unsigned_bytes,
                    attempt,
                };
                let value = serde_json::to_value(&record).map_err(|err| {
                    JobError::coded(ERROR_BAD_RECEIPT, format!("encode prepared step: {err}"))
                })?;
                operations::record_step(STEP_PREPARED, &value)
                    .await
                    .map_err(|err| JobError::coded("polar.db_error", err))?;

                tracing::info!(
                    id = %ctx.operation_id,
                    commit = %ctx.input.source_commit,
                    build = %record.build_number,
                    version = %record.marketing_version,
                    attempt,
                    "completed Polar prepare phase on nick"
                );
                return Ok(record);
            }
            Ok(action_result) => {
                let code = action_result
                    .error_code
                    .as_deref()
                    .unwrap_or(orbit_proto::ACTION_FAILED);
                let msg = action_result
                    .error
                    .as_deref()
                    .unwrap_or("Polar prepare phase failed");
                if code == orbit_proto::rpc::CANCELLED {
                    return Err(orbit_proto::rpc::cancelled());
                }
                if error_code::is_transient(code) || code == AGENT_INTERRUPTED_CODE {
                    record_settled_transient("prepare", attempt, code).await?;
                    uncertain_replays = 0;
                    let delay = ctx.backoff.delay_for(wait_index);
                    wait_index = wait_index.saturating_add(1);
                    tracing::info!(
                        id = %ctx.operation_id,
                        commit = %ctx.input.source_commit,
                        attempt,
                        error_code = code,
                        delay_secs = delay.as_secs(),
                        "Polar prepare settled with retryable error; advancing step after backoff"
                    );
                    let _ =
                        record_operation_transient(ctx.operation_id, ctx.input, code, msg).await;
                    let watch_locks = if code == error_code::BUSY {
                        LockWatch::Release
                    } else {
                        LockWatch::Ignore
                    };
                    wait_for_retry_or_return(ctx, delay, watch_locks, WakePolicy::Backoff).await?;
                    continue;
                }
                return Err(
                    fail_and_audit(ctx.operation_id, ctx.input, code, msg.to_owned()).await,
                );
            }
            Err(err) => {
                if err.code() == orbit_proto::rpc::CANCELLED
                    || err.code() == "operation.order_id_invalid"
                {
                    return Err(err);
                }
                // Uncertain outcome (timeout/transport): do NOT advance step number so replay uses
                // the exact same stable order ID against nick's journal.
                uncertain_replays = uncertain_replays.saturating_add(1);
                if uncertain_replays > ctx.backoff.max_uncertain_replays {
                    return Err(fail_and_audit(
                        ctx.operation_id,
                        ctx.input,
                        err.code(),
                        format!(
                            "Polar prepare uncertain replay limit ({}) exceeded: {}",
                            ctx.backoff.max_uncertain_replays,
                            err.message()
                        ),
                    )
                    .await);
                }
                let delay = ctx.backoff.delay_for(wait_index);
                wait_index = wait_index.saturating_add(1);
                tracing::warn!(
                    id = %ctx.operation_id,
                    commit = %ctx.input.source_commit,
                    attempt,
                    replay = uncertain_replays,
                    error_code = err.code(),
                    delay_secs = delay.as_secs(),
                    "Polar prepare outcome uncertain; replaying same stable order ID after backoff"
                );
                let _ = record_operation_transient(
                    ctx.operation_id,
                    ctx.input,
                    err.code(),
                    err.message(),
                )
                .await;
                wait_for_retry_or_return(ctx, delay, LockWatch::Ignore, WakePolicy::Backoff)
                    .await?;
            }
        }
    }
}

async fn run_deliver_phase<G, GF, R, RF, D>(
    ctx: &mut PhaseContext<'_, G, R, D>,
    prepared: &PreparedStepRecord,
) -> Result<DeliveredStepRecord, JobError>
where
    G: FnMut() -> GF + Send,
    GF: Future<Output = db::Result<bool>> + Send,
    R: FnMut(String, u64, u32, u64) -> RF + Send,
    RF: Future<Output = crate::github::Result<PolarRevalidation>> + Send,
{
    let mut wait_index: u32 = 0;
    let mut uncertain_replays: u32 = 0;

    loop {
        let attempt = next_phase_attempt("deliver").await?;
        if attempt >= ctx.backoff.max_transient_attempts {
            return Err(fail_and_audit(
                ctx.operation_id,
                ctx.input,
                error_code::UNAVAILABLE,
                format!(
                    "Polar deliver exceeded maximum transient attempts ({})",
                    ctx.backoff.max_transient_attempts
                ),
            )
            .await);
        }

        // Always revalidate automation gate, GitHub eligibility, and non-supersession before deliver.
        if check_gate_and_eligibility(ctx, &mut wait_index)
            .await?
            .is_none()
        {
            continue;
        }

        let claim = match acquire_nick_for_dispatch(
            ctx.gateway,
            ctx.operation_id,
            ctx.target_node,
            ctx.input,
        )
        .await?
        {
            NickAcquire::Ready(claim) => claim,
            NickAcquire::Retry { watch_locks } => {
                let delay = ctx.backoff.delay_for(wait_index);
                wait_index = wait_index.saturating_add(1);
                wait_for_retry_or_return(ctx, delay, watch_locks, WakePolicy::Backoff).await?;
                continue;
            }
        };

        let order = PolarOrder::Deliver {
            release_id: ctx.input.release_id.clone(),
            source_commit: ctx.input.source_commit.clone(),
            ci_run_id: ctx.input.ci_run_id,
            ci_run_attempt: ctx.input.ci_run_attempt,
            build_number: prepared.build_number.clone(),
            unsigned_sha256: prepared.unsigned_sha256.clone(),
            evidence_sha256: prepared.evidence_sha256.clone(),
        };
        if let Err(msg) = order.validate() {
            drop(claim);
            return Err(fail_and_audit(
                ctx.operation_id,
                ctx.input,
                error_code::VALIDATION_FAILED,
                msg,
            )
            .await);
        }

        let step_name = format!("deliver-{attempt}");
        let reply = send_polar_step(ctx.gateway, ctx.target_node, &step_name, &order).await;
        // Release the Polar lock immediately before any backoff or settlement.
        drop(claim);

        match reply {
            Ok(action_result) if action_result.ok => {
                let receipt: PolarReceipt =
                    serde_json::from_value(action_result.output).map_err(|err| {
                        JobError::coded(
                            ERROR_BAD_RECEIPT,
                            format!("malformed Polar deliver receipt: {err}"),
                        )
                    })?;
                if let Err(msg) = receipt.validate_against(&order) {
                    return Err(fail_and_audit(
                        ctx.operation_id,
                        ctx.input,
                        ERROR_BAD_RECEIPT,
                        msg,
                    )
                    .await);
                }
                let PolarReceipt::Delivered {
                    release_id,
                    source_commit,
                    marketing_version,
                    build_number,
                    unsigned_sha256,
                    status,
                    signed_sha256,
                    app_launched,
                } = receipt
                else {
                    return Err(fail_and_audit(
                        ctx.operation_id,
                        ctx.input,
                        ERROR_BAD_RECEIPT,
                        "expected delivered receipt for deliver order".into(),
                    )
                    .await);
                };
                if marketing_version != prepared.marketing_version
                    || build_number != prepared.build_number
                    || unsigned_sha256 != prepared.unsigned_sha256
                    || app_launched
                {
                    return Err(fail_and_audit(
                        ctx.operation_id,
                        ctx.input,
                        ERROR_BAD_RECEIPT,
                        "deliver receipt metadata disagreed with prepared Polar release".into(),
                    )
                    .await);
                }

                let delivered = DeliveredStepRecord {
                    release_id,
                    source_commit,
                    ci_run_id: ctx.input.ci_run_id,
                    ci_run_attempt: ctx.input.ci_run_attempt,
                    marketing_version,
                    build_number,
                    unsigned_sha256,
                    evidence_sha256: prepared.evidence_sha256.clone(),
                    unsigned_bytes: prepared.unsigned_bytes,
                    status,
                    signed_sha256,
                    app_launched,
                    attempt,
                };
                tracing::info!(
                    id = %ctx.operation_id,
                    commit = %ctx.input.source_commit,
                    build = %delivered.build_number,
                    version = %delivered.marketing_version,
                    status = %delivered.status,
                    attempt,
                    "completed Polar deliver phase on nick"
                );
                return Ok(delivered);
            }
            Ok(action_result) => {
                let code = action_result
                    .error_code
                    .as_deref()
                    .unwrap_or(orbit_proto::ACTION_FAILED);
                let msg = action_result
                    .error
                    .as_deref()
                    .unwrap_or("Polar deliver phase failed");
                if code == orbit_proto::rpc::CANCELLED {
                    return Err(orbit_proto::rpc::cancelled());
                }
                if error_code::is_transient(code) {
                    record_settled_transient("deliver", attempt, code).await?;
                    uncertain_replays = 0;
                    let delay = ctx.backoff.delay_for(wait_index);
                    wait_index = wait_index.saturating_add(1);
                    tracing::info!(
                        id = %ctx.operation_id,
                        commit = %ctx.input.source_commit,
                        attempt,
                        error_code = code,
                        delay_secs = delay.as_secs(),
                        "Polar deliver settled with transient error; advancing step after backoff"
                    );
                    let _ =
                        record_operation_transient(ctx.operation_id, ctx.input, code, msg).await;
                    let watch_locks = if code == error_code::BUSY {
                        LockWatch::Release
                    } else {
                        LockWatch::Ignore
                    };
                    wait_for_retry_or_return(ctx, delay, watch_locks, WakePolicy::Backoff).await?;
                    continue;
                }
                if code == AGENT_INTERRUPTED_CODE {
                    // Agent journaled `operation.interrupted` after restarting mid-deliver.
                    // Allow at most ONE bounded recovery step through nick's worker ledger:
                    // nick replays `AlreadyInstalled` when confirmed or fails closed with
                    // `polar.deliver_failed` on ambiguous state (never blindly re-signing).
                    let already_recovered =
                        operations::load_step(STEP_DELIVER_INTERRUPTED_RECOVERY)
                            .await
                            .map_err(|err| JobError::coded("polar.db_error", err))?
                            .is_some();
                    if already_recovered {
                        return Err(fail_and_audit(
                            ctx.operation_id,
                            ctx.input,
                            error_code::DELIVER_FAILED,
                            "Polar deliver was interrupted again during worker-ledger recovery; refusing further automatic retries".into(),
                        )
                        .await);
                    }
                    operations::record_step(
                        STEP_DELIVER_INTERRUPTED_RECOVERY,
                        &json!({
                            "from_attempt": attempt,
                            "at": Utc::now(),
                        }),
                    )
                    .await
                    .map_err(|err| JobError::coded("polar.db_error", err))?;
                    record_settled_transient("deliver", attempt, code).await?;
                    uncertain_replays = 0;
                    let delay = ctx.backoff.delay_for(wait_index);
                    wait_index = wait_index.saturating_add(1);
                    tracing::warn!(
                        id = %ctx.operation_id,
                        commit = %ctx.input.source_commit,
                        attempt,
                        delay_secs = delay.as_secs(),
                        "Polar deliver interrupted on nick; scheduling single worker-ledger recovery step after backoff"
                    );
                    let _ =
                        record_operation_transient(ctx.operation_id, ctx.input, code, msg).await;
                    wait_for_retry_or_return(ctx, delay, LockWatch::Ignore, WakePolicy::Backoff)
                        .await?;
                    continue;
                }
                // Permanent failure (including polar.deliver_failed / policy / evidence): never
                // silently re-sign or retry.
                return Err(
                    fail_and_audit(ctx.operation_id, ctx.input, code, msg.to_owned()).await,
                );
            }
            Err(err) => {
                if err.code() == orbit_proto::rpc::CANCELLED
                    || err.code() == "operation.order_id_invalid"
                {
                    return Err(err);
                }
                // Uncertain outcome (timeout/transport): NEVER increment step number; replay exact
                // same stable order ID so nick's journal replays or refuses ambiguous re-signing.
                uncertain_replays = uncertain_replays.saturating_add(1);
                if uncertain_replays > ctx.backoff.max_uncertain_replays {
                    return Err(fail_and_audit(
                        ctx.operation_id,
                        ctx.input,
                        err.code(),
                        format!(
                            "Polar deliver uncertain replay limit ({}) exceeded: {}",
                            ctx.backoff.max_uncertain_replays,
                            err.message()
                        ),
                    )
                    .await);
                }
                let delay = ctx.backoff.delay_for(wait_index);
                wait_index = wait_index.saturating_add(1);
                tracing::warn!(
                    id = %ctx.operation_id,
                    commit = %ctx.input.source_commit,
                    attempt,
                    replay = uncertain_replays,
                    error_code = err.code(),
                    delay_secs = delay.as_secs(),
                    "Polar deliver outcome uncertain; replaying same stable order ID after backoff"
                );
                let _ = record_operation_transient(
                    ctx.operation_id,
                    ctx.input,
                    err.code(),
                    err.message(),
                )
                .await;
                wait_for_retry_or_return(ctx, delay, LockWatch::Ignore, WakePolicy::Backoff)
                    .await?;
            }
        }
    }
}

/// Evaluates GitHub revalidation and settles immediately if the commit was superseded,
/// became ineligible, or has invalid configuration.
async fn evaluate_revalidation<R, RF>(
    operation_id: Uuid,
    input: &PolarOperationInput,
    revalidate: &mut R,
) -> Result<RevalidationOutcome, JobError>
where
    R: FnMut(String, u64, u32, u64) -> RF + Send,
    RF: Future<Output = crate::github::Result<PolarRevalidation>> + Send,
{
    match revalidate(
        input.source_commit.clone(),
        input.ci_run_id,
        input.ci_run_attempt,
        input.ci_artifact_id,
    )
    .await
    {
        Ok(PolarRevalidation::Eligible {
            inspection,
            candidate,
        }) => {
            if let Some(newer) = newer_or_equal_delivered_on_main(&inspection, &input.source_commit)
                .await
                .map_err(|err| JobError::coded("polar.db_error", operations::db_err(err)))?
            {
                let msg = format!(
                    "Polar commit {} was superseded by already-delivered commit {newer}",
                    input.source_commit
                );
                super::automation::wake().await;
                return Err(fail_and_audit(operation_id, input, ERROR_SUPERSEDED, msg).await);
            }
            Ok(RevalidationOutcome::Eligible(candidate))
        }
        Ok(PolarRevalidation::Superseded { newer_commit, .. }) => {
            let msg = format!(
                "Polar commit {} was superseded by newer verified commit {newer_commit}",
                input.source_commit
            );
            super::automation::wake().await;
            Err(fail_and_audit(operation_id, input, ERROR_SUPERSEDED, msg).await)
        }
        Ok(PolarRevalidation::Ineligible { code, message }) => {
            Err(fail_and_audit(operation_id, input, code, message).await)
        }
        Err(GitHubError::Invalid(what)) => Err(fail_and_audit(
            operation_id,
            input,
            error_code::POLICY_VIOLATION,
            format!("invalid Polar revalidation configuration: {what}"),
        )
        .await),
        Err(err) => Ok(RevalidationOutcome::TransientGitHubError(err)),
    }
}

/// Checks automation gate and GitHub revalidation before a phase dispatch.
///
/// Returns `Ok(Some(candidate))` when eligible to proceed, `Ok(None)` after sleeping a bounded
/// backoff interval (when automation is paused/disabled or GitHub is transiently unreachable), or
/// `Err` when permanently ineligible or superseded.
async fn check_gate_and_eligibility<G, GF, R, RF, D>(
    ctx: &mut PhaseContext<'_, G, R, D>,
    wait_index: &mut u32,
) -> Result<Option<Box<VerifiedCiSigningInput>>, JobError>
where
    G: FnMut() -> GF + Send,
    GF: Future<Output = db::Result<bool>> + Send,
    R: FnMut(String, u64, u32, u64) -> RF + Send,
    RF: Future<Output = crate::github::Result<PolarRevalidation>> + Send,
{
    let open = (ctx.gate_open)()
        .await
        .map_err(|err| JobError::coded("polar.db_error", operations::db_err(err)))?;
    if !open {
        let delay = ctx.backoff.delay_for(*wait_index);
        *wait_index = wait_index.saturating_add(1);
        wait_for_retry_or_return(ctx, delay, LockWatch::Ignore, WakePolicy::GateClosed).await?;
        return Ok(None);
    }

    match evaluate_revalidation(ctx.operation_id, ctx.input, ctx.revalidate).await? {
        RevalidationOutcome::Eligible(candidate) => Ok(Some(candidate)),
        RevalidationOutcome::TransientGitHubError(err) => {
            let delay = ctx.backoff.delay_for(*wait_index);
            *wait_index = wait_index.saturating_add(1);
            tracing::warn!(
                id = %ctx.operation_id,
                commit = %ctx.input.source_commit,
                %err,
                delay_secs = delay.as_secs(),
                "transient GitHub failure revalidating Polar eligibility; backing off"
            );
            wait_for_retry_or_return(ctx, delay, LockWatch::Ignore, WakePolicy::Backoff).await?;
            Ok(None)
        }
    }
}

/// Verifies `nick` readiness and atomically claims both [`polar_lock_key`] and
/// [`polar_node_lock_key`] (`Node:nick`) for one active phase dispatch.
///
/// Holding `Node:nick` alongside `polar_lock_key` prevents fleet `tool.update` from restarting
/// `nick`'s agent mid-build or mid-deliver while leaving unrelated nodes and `mini` signing
/// unblocked. Callers drop the returned claim immediately after the phase order returns so locks
/// are never held across backoff intervals or phase transitions (preventing self-deadlock with
/// [`check_polar_host_ready`]).
///
/// Returns `Ok(NickAcquire::Ready(claim))` when ready, `Ok(NickAcquire::Retry { .. })` when `nick`
/// is offline/busy/outdated, or `Err` on permanent host refusal.
async fn acquire_nick_for_dispatch(
    gateway: &AppState,
    operation_id: Uuid,
    target_node: &str,
    input: &PolarOperationInput,
) -> Result<NickAcquire, JobError> {
    let expected_agent = effective_target_agent_sha(input)
        .await
        .map_err(|err| JobError::coded("polar.db_error", operations::db_err(err)))?;
    match check_polar_host_ready(gateway, target_node, expected_agent.as_deref())
        .await
        .map_err(|err| JobError::coded("polar.db_error", operations::db_err(err)))?
    {
        PolarHostReadiness::Ready => {
            match gateway.locks.try_claim([
                polar_lock_key(target_node),
                polar_node_lock_key(target_node),
            ]) {
                Ok(claim) => {
                    // Close the TOCTOU window between readiness and lock acquisition against any
                    // database-recorded node operation on the delivery host.
                    let node_op_running = db::has_running_node_operation(target_node)
                        .await
                        .map_err(|err| {
                            JobError::coded("polar.db_error", operations::db_err(err))
                        })?;
                    if node_op_running {
                        drop(claim);
                        return Ok(NickAcquire::Retry {
                            watch_locks: LockWatch::Release,
                        });
                    }
                    Ok(NickAcquire::Ready(claim))
                }
                Err(_) => Ok(NickAcquire::Retry {
                    watch_locks: LockWatch::Release,
                }),
            }
        }
        PolarHostReadiness::NotRegistered => Err(fail_and_audit(
            operation_id,
            input,
            error_code::HOST_REFUSED,
            format!("approved iOS delivery host {target_node} is no longer registered"),
        )
        .await),
        PolarHostReadiness::HostRefused(msg) => {
            Err(fail_and_audit(operation_id, input, error_code::HOST_REFUSED, msg).await)
        }
        PolarHostReadiness::Offline(msg) => {
            let _ = record_operation_transient(operation_id, input, "node.offline", &msg).await;
            Ok(NickAcquire::Retry {
                watch_locks: LockWatch::Ignore,
            })
        }
        PolarHostReadiness::AgentOutdated(msg) => {
            let _ =
                record_operation_transient(operation_id, input, "polar.agent_outdated", &msg).await;
            Ok(NickAcquire::Retry {
                watch_locks: LockWatch::Release,
            })
        }
        PolarHostReadiness::BusyNode | PolarHostReadiness::BusyPolar => Ok(NickAcquire::Retry {
            watch_locks: LockWatch::Release,
        }),
    }
}

/// Sends one typed sealed [`PolarOrder`] to `target_node` using its deterministic step order ID
/// (`<operation>.macos.polar-release.<step>`), preserving the distinction between uncertain
/// transport/timeout errors (`Err`) and settled agent receipts (`Ok(ActionResult)`).
async fn send_polar_step(
    gateway: &AppState,
    target_node: &str,
    step: &str,
    order: &PolarOrder,
) -> Result<orbit_proto::ActionResult, JobError> {
    let params = serde_json::to_value(order).map_err(|err| {
        JobError::coded(
            error_code::VALIDATION_FAILED,
            format!("serialize PolarOrder: {err}"),
        )
    })?;
    let order_id = operations::step_order_id(action::MACOS_POLAR_RELEASE, step);
    operations::send_order_receipt(
        gateway,
        target_node,
        action::MACOS_POLAR_RELEASE,
        params,
        order_id,
    )
    .await
}

/// Scans `operation_steps` for prior settled transient failures of `phase` (`prepare` or
/// `deliver`) and returns the next active attempt number `n`.
///
/// Uncertain outcomes never write a settled-transient marker, so replay keeps the same `n` and
/// therefore the exact same stable order ID.
async fn next_phase_attempt(phase: &str) -> Result<u32, JobError> {
    let mut attempt: u32 = 0;
    loop {
        let marker = format!("{phase}-settled-transient-{attempt}");
        let settled = operations::load_step(&marker)
            .await
            .map_err(|err| JobError::coded("polar.db_error", err))?;
        if settled.is_none() {
            return Ok(attempt);
        }
        attempt = attempt
            .checked_add(1)
            .ok_or_else(|| JobError::coded(error_code::UNAVAILABLE, "attempt counter overflow"))?;
    }
}

async fn record_settled_transient(phase: &str, attempt: u32, code: &str) -> Result<(), JobError> {
    let marker = format!("{phase}-settled-transient-{attempt}");
    operations::record_step(
        &marker,
        &json!({
            "code": code,
            "at": Utc::now(),
        }),
    )
    .await
    .map_err(|err| JobError::coded("polar.db_error", err))
}

/// Waits up to `delay` with NO Polar locks held, waking immediately if `nick` transitions online
/// or updates its `runtime_version`, if a watched lock releases, or if the Operation is cancelled.
///
/// Under [`WakePolicy::Backoff`], `polar_wake()` notifications only revalidate whether the
/// operation was superseded/ineligible (settling promptly if so) and never bypass the backoff
/// deadline to re-dispatch early. Under [`WakePolicy::GateClosed`], `polar_wake()` rechecks the
/// automation gate and returns promptly once it opens.
async fn wait_for_retry_or_return<G, GF, R, RF, D>(
    ctx: &mut PhaseContext<'_, G, R, D>,
    delay: Duration,
    watch_locks: LockWatch,
    wake_policy: WakePolicy,
) -> Result<(), JobError>
where
    G: FnMut() -> GF + Send,
    GF: Future<Output = db::Result<bool>> + Send,
    R: FnMut(String, u64, u32, u64) -> RF + Send,
    RF: Future<Output = crate::github::Result<PolarRevalidation>> + Send,
{
    let PhaseContext {
        gateway,
        operation_id,
        target_node,
        input,
        wake,
        presence_rx,
        gate_open,
        revalidate,
        ..
    } = ctx;
    let operation_id = *operation_id;
    let target_node = *target_node;
    let was_online = gateway.presence.is_online(target_node);
    let prev_runtime = gateway
        .presence
        .online_agent(target_node)
        .and_then(|hb| hb.runtime_version);
    let mut lock_releases =
        (watch_locks == LockWatch::Release).then(|| gateway.locks.releases(Some(delay)));

    operations::cancel::wait(async {
        let timer = tokio::time::sleep(delay);
        tokio::pin!(timer);

        loop {
            tokio::select! {
                biased;
                () = &mut timer => return Ok(()),
                changed = async {
                    match wake_policy {
                        WakePolicy::Backoff => presence_rx.changed().await,
                        WakePolicy::GateClosed => std::future::pending().await,
                    }
                } => {
                    if changed.is_err() {
                        return Ok(());
                    }
                    let now_online = gateway.presence.is_online(target_node);
                    let now_runtime = gateway
                        .presence
                        .online_agent(target_node)
                        .and_then(|hb| hb.runtime_version);
                    if (now_online && !was_online) || (now_online && now_runtime != prev_runtime) {
                        return Ok(());
                    }
                }
                released = async {
                    match lock_releases.as_mut() {
                        Some(r) => r.next().await,
                        None => std::future::pending::<bool>().await,
                    }
                } => {
                    if !released {
                        return Ok(());
                    }
                    if !gateway.locks.held(&polar_node_lock_key(target_node))
                        && !gateway.locks.held(&polar_lock_key(target_node))
                    {
                        return Ok(());
                    }
                }
                () = wake.notified() => {
                    let open = gate_open()
                        .await
                        .map_err(|err| JobError::coded("polar.db_error", operations::db_err(err)))?;
                    match wake_policy {
                        WakePolicy::GateClosed => {
                            if open {
                                return Ok(());
                            }
                        }
                        WakePolicy::Backoff => {
                            if !open {
                                continue;
                            }
                            match evaluate_revalidation(
                                operation_id,
                                input,
                                revalidate,
                            )
                            .await?
                            {
                                RevalidationOutcome::Eligible(_) => {}
                                RevalidationOutcome::TransientGitHubError(err) => {
                                    tracing::debug!(
                                        id = %operation_id,
                                        commit = %input.source_commit,
                                        %err,
                                        "transient GitHub failure during Polar backoff wake revalidation; continuing backoff"
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    })
    .await
}

async fn effective_target_agent_sha(input: &PolarOperationInput) -> db::Result<Option<String>> {
    let latest: Option<String> =
        db::sql("SELECT last_rolled_out_agent_sha FROM gateway_fleet_rollout WHERE id = 1")?
            .select_one()
            .await?
            .map(|row| row.try_get::<Option<String>>(0))
            .transpose()?
            .flatten();
    Ok(latest
        .filter(|sha| is_valid_source_commit(sha))
        .or_else(|| input.target_agent_sha.clone()))
}

async fn open_polar_operation() -> db::Result<Option<Uuid>> {
    let id: Option<String> = db::sql(
        "SELECT id FROM operations
         WHERE kind = ?1 AND status IN ('queued', 'running')
         ORDER BY rowid DESC LIMIT 1",
    )?
    .bind(kinds::MACOS_POLAR_RELEASE)
    .scalar()
    .await?;
    Ok(id.and_then(|s| s.parse().ok()))
}

/// Returns the settlement timestamp of the most recent succeeded `macos.polar_release` operation,
/// or `None` when Polar has never been delivered yet.
async fn last_successful_polar_delivery_at() -> db::Result<Option<DateTime<Utc>>> {
    let row = db::sql(
        "SELECT COALESCE(finished_at, created_at)
         FROM operations
         WHERE kind = ?1 AND status = 'succeeded'
         ORDER BY COALESCE(finished_at, created_at) DESC, rowid DESC
         LIMIT 1",
    )?
    .bind(kinds::MACOS_POLAR_RELEASE)
    .select_one()
    .await?;
    match row {
        Some(row) => db::opt_time(&row, 0),
        None => Ok(None),
    }
}

/// Computes the monotonic deadline until the post-delivery Polar cooldown expires, or `None` when
/// no prior delivery exists, the stored `delivered_at` is skewed into the future
/// (`now_utc < delivered_at`), or the cooldown has already elapsed.
async fn polar_cooldown_deadline(
    now_utc: DateTime<Utc>,
    now_instant: tokio::time::Instant,
    cooldown: Duration,
) -> db::Result<Option<tokio::time::Instant>> {
    if cooldown.is_zero() {
        return Ok(None);
    }
    let Some(delivered_at) = last_successful_polar_delivery_at().await? else {
        return Ok(None);
    };
    if now_utc < delivered_at {
        return Ok(None);
    }
    let Some(cooldown_delta) = TimeDelta::from_std(cooldown).ok() else {
        return Ok(None);
    };
    let elapsed = now_utc - delivered_at;
    if elapsed >= cooldown_delta {
        return Ok(None);
    }
    let Some(remaining) = (cooldown_delta - elapsed).to_std().ok() else {
        return Ok(None);
    };
    Ok((!remaining.is_zero())
        .then(|| now_instant.checked_add(remaining))
        .flatten())
}

/// Returns a previously succeeded Polar commit if it equals or descends from `candidate_commit` on
/// `inspection.main_commits`, preventing any older commit from superseding a newer delivered build.
async fn newer_or_equal_delivered_on_main(
    inspection: &SigningInspection,
    candidate_commit: &str,
) -> db::Result<Option<String>> {
    let rows = db::sql(
        "SELECT json_extract(params, '$.source_commit')
         FROM operations
         WHERE kind = ?1 AND status = 'succeeded'
         ORDER BY rowid DESC LIMIT 64",
    )?
    .bind(kinds::MACOS_POLAR_RELEASE)
    .select()
    .await?;
    for row in rows {
        let Some(delivered): Option<String> = row.try_get(0)? else {
            continue;
        };
        if delivered == candidate_commit
            || inspection.is_same_or_descendant_on_main(&delivered, candidate_commit)
        {
            return Ok(Some(delivered));
        }
    }
    Ok(None)
}

async fn fail_and_audit(
    operation_id: Uuid,
    input: &PolarOperationInput,
    code: &str,
    message: String,
) -> JobError {
    let redacted = orbit_redact::redact_credentials(&message);
    tracing::warn!(
        id = %operation_id,
        commit = %input.source_commit,
        run_id = input.ci_run_id,
        run_attempt = input.ci_run_attempt,
        error_code = code,
        message = %redacted,
        "Polar release settled without delivery"
    );
    let outcome = if code == ERROR_SUPERSEDED {
        "superseded"
    } else {
        "failed"
    };
    let _ = activities::insert(&NewActivity {
        request_id: Uuid::new_v4().to_string(),
        command: AUDIT_COMMAND.into(),
        method: "SYSTEM".into(),
        path: AUDIT_PATH.into(),
        status: "failed",
        http_status: None,
        error_code: Some(code.to_owned()),
        message: Some(redacted.clone()),
        caller_node: None,
        caller_ip: None,
        target_node: input.target_node.clone(),
        target_type: Some("polar_release".into()),
        target_id: Some(input.release_id.clone()),
        operation_id: Some(operation_id.to_string()),
        duration_ms: 0,
        properties: json!({
            "release_id": input.release_id,
            "source_commit": input.source_commit,
            "idempotency_key": input.idempotency_key,
            "ci_run_id": input.ci_run_id,
            "ci_run_attempt": input.ci_run_attempt,
            "ci_artifact_id": input.ci_artifact_id,
            "outcome": outcome,
        }),
        created_at: Utc::now(),
    })
    .await;
    JobError::coded(code, redacted)
}

async fn record_delivery_success(
    operation_id: Uuid,
    input: &PolarOperationInput,
    delivered: &DeliveredStepRecord,
) -> db::Result<()> {
    activities::insert(&NewActivity {
        request_id: Uuid::new_v4().to_string(),
        command: AUDIT_COMMAND.into(),
        method: "SYSTEM".into(),
        path: AUDIT_PATH.into(),
        status: "succeeded",
        http_status: Some(200),
        error_code: None,
        message: None,
        caller_node: None,
        caller_ip: None,
        target_node: input.target_node.clone(),
        target_type: Some("polar_release".into()),
        target_id: Some(input.release_id.clone()),
        operation_id: Some(operation_id.to_string()),
        duration_ms: 0,
        properties: json!({
            "release_id": delivered.release_id,
            "source_commit": delivered.source_commit,
            "idempotency_key": input.idempotency_key,
            "ci_run_id": delivered.ci_run_id,
            "ci_run_attempt": delivered.ci_run_attempt,
            "ci_artifact_id": input.ci_artifact_id,
            "marketing_version": delivered.marketing_version,
            "build_number": delivered.build_number,
            "unsigned_sha256": delivered.unsigned_sha256.as_str(),
            "evidence_sha256": delivered.evidence_sha256.as_str(),
            "unsigned_bytes": delivered.unsigned_bytes,
            "status": delivered.status.as_str(),
            "signed_sha256": delivered.signed_sha256.as_ref().map(Sha256Hex::as_str),
            "app_launched": delivered.app_launched,
            "outcome": "delivered",
        }),
        created_at: Utc::now(),
    })
    .await?;
    Ok(())
}

async fn record_operation_transient(
    operation_id: Uuid,
    input: &PolarOperationInput,
    code: &str,
    message: &str,
) -> db::Result<()> {
    let existing: Option<i64> = db::sql(
        "SELECT 1 FROM activities
         WHERE command = ?1
           AND target_type = 'polar_release'
           AND target_id = ?2
           AND operation_id = ?3
           AND coalesce(error_code, '') = ?4
           AND json_extract(properties, '$.outcome') = 'transient'
         LIMIT 1",
    )?
    .bind(AUDIT_COMMAND)
    .bind(&input.release_id)
    .bind(operation_id.to_string())
    .bind(code)
    .scalar()
    .await?;
    if existing.is_some() {
        return Ok(());
    }
    activities::insert(&NewActivity {
        request_id: Uuid::new_v4().to_string(),
        command: AUDIT_COMMAND.into(),
        method: "SYSTEM".into(),
        path: AUDIT_PATH.into(),
        status: "failed",
        http_status: None,
        error_code: Some(code.to_owned()),
        message: Some(orbit_redact::redact_credentials(message)),
        caller_node: None,
        caller_ip: None,
        target_node: input.target_node.clone(),
        target_type: Some("polar_release".into()),
        target_id: Some(input.release_id.clone()),
        operation_id: Some(operation_id.to_string()),
        duration_ms: 0,
        properties: json!({
            "release_id": input.release_id,
            "source_commit": input.source_commit,
            "idempotency_key": input.idempotency_key,
            "ci_run_id": input.ci_run_id,
            "ci_run_attempt": input.ci_run_attempt,
            "outcome": "transient",
        }),
        created_at: Utc::now(),
    })
    .await?;
    Ok(())
}

async fn record_rejection_if_new(
    target_node: Option<&str>,
    error: &SigningVerificationError,
) -> db::Result<()> {
    let target_id = format!(
        "polar-{}",
        error.source_commit.as_deref().unwrap_or("unknown")
    );
    let existing: Option<i64> = db::sql(
        "SELECT 1 FROM activities
         WHERE command = ?1
           AND target_type = 'polar_release'
           AND target_id = ?2
           AND error_code = ?3
           AND coalesce(json_extract(properties, '$.ci_run_id'), -1) = ?4
           AND coalesce(json_extract(properties, '$.ci_run_attempt'), -1) = ?5
           AND json_extract(properties, '$.outcome') = 'rejected'
         LIMIT 1",
    )?
    .bind(AUDIT_COMMAND)
    .bind(&target_id)
    .bind(error.code)
    .bind(error.run_id.unwrap_or(-1))
    .bind(error.run_attempt.map(i64::from).unwrap_or(-1))
    .scalar()
    .await?;
    if existing.is_some() {
        return Ok(());
    }

    tracing::warn!(
        commit = error.source_commit.as_deref().unwrap_or("unknown"),
        run_id = error.run_id,
        run_attempt = error.run_attempt,
        error_code = error.code,
        message = %error.message,
        "rejected CI Polar candidate during provenance verification"
    );

    activities::insert(&NewActivity {
        request_id: Uuid::new_v4().to_string(),
        command: AUDIT_COMMAND.into(),
        method: "SYSTEM".into(),
        path: AUDIT_PATH.into(),
        status: "failed",
        http_status: Some(422),
        error_code: Some(error.code.to_owned()),
        message: Some(orbit_redact::redact_credentials(&error.message)),
        caller_node: None,
        caller_ip: None,
        target_node: target_node.map(str::to_owned),
        target_type: Some("polar_release".into()),
        target_id: Some(target_id),
        operation_id: None,
        duration_ms: 0,
        properties: json!({
            "source_commit": error.source_commit,
            "ci_run_id": error.run_id,
            "ci_run_attempt": error.run_attempt,
            "ci_artifact_id": error.artifact_id,
            "outcome": "rejected",
        }),
        created_at: Utc::now(),
    })
    .await?;
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal Polar delivery audit deduplication helper"
)]
async fn record_audit_if_new(
    target_node: Option<&str>,
    candidate: &VerifiedCiSigningInput,
    key: &str,
    outcome: &'static str,
    status: &'static str,
    code: Option<&str>,
    message: Option<&str>,
    operation_id: Option<Uuid>,
) -> db::Result<()> {
    let target_id = format!("polar-{}", candidate.source_commit);
    let existing: Option<i64> = db::sql(
        "SELECT 1 FROM activities
         WHERE command = ?1
           AND target_type = 'polar_release'
           AND target_id = ?2
           AND coalesce(error_code, '') = ?3
           AND json_extract(properties, '$.ci_run_id') = ?4
           AND json_extract(properties, '$.ci_run_attempt') = ?5
           AND json_extract(properties, '$.outcome') = ?6
         LIMIT 1",
    )?
    .bind(AUDIT_COMMAND)
    .bind(&target_id)
    .bind(code.unwrap_or(""))
    .bind(candidate.run_id)
    .bind(i64::from(candidate.run_attempt))
    .bind(outcome)
    .scalar()
    .await?;
    if existing.is_some() {
        return Ok(());
    }

    activities::insert(&NewActivity {
        request_id: Uuid::new_v4().to_string(),
        command: AUDIT_COMMAND.into(),
        method: "SYSTEM".into(),
        path: AUDIT_PATH.into(),
        status,
        http_status: None,
        error_code: code.map(str::to_owned),
        message: message.map(orbit_redact::redact_credentials),
        caller_node: None,
        caller_ip: None,
        target_node: target_node.map(str::to_owned),
        target_type: Some("polar_release".into()),
        target_id: Some(target_id),
        operation_id: operation_id.map(|id| id.to_string()),
        duration_ms: 0,
        properties: json!({
            "repository": candidate.repository,
            "repository_id": candidate.repository_id,
            "source_commit": candidate.source_commit,
            "idempotency_key": key,
            "workflow_path": candidate.workflow_path,
            "ci_run_id": candidate.run_id,
            "ci_run_number": candidate.run_number,
            "ci_run_attempt": candidate.run_attempt,
            "ci_artifact_id": candidate.artifact_id,
            "outcome": outcome,
        }),
        created_at: Utc::now(),
    })
    .await?;
    Ok(())
}

#[cfg(test)]
#[path = "polar_tests.rs"]
mod tests;
