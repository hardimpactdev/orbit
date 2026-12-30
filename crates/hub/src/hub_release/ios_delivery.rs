//! Hub-internal durable orchestration for generic, config-driven automated iOS device delivery.
//!
//! Invoked strictly from enabled, adopted, unpaused Hub release automation when no Hub
//! self-update or fleet rollout is active, driven exclusively by enabled `release_pipelines` rows
//! where `kind == PipelineKind::IosDevice`. Uses existing `operations`, `operation_steps`,
//! `operation_idempotency_keys`, and `activities` tables with zero new public endpoints or MCP
//! tools:
//!
//! - One durable logical release Operation per `auto:ios:<pipeline_id>:<commit>`.
//! - Delivery Mac retains unsigned/signed artifact bytes locally; Hub sends typed sealed
//!   `macos.ios_delivery` orders (`phase = "prepare"` then `phase = "deliver"`) via
//!   `operations::send_order_receipt` with stable `step_order_id` names.
//! - Revalidates GitHub first-parent branch eligibility, non-supersession, automation gate, and
//!   fresh deployed delivery-node agent readiness before dispatching `prepare` and before
//!   dispatching `deliver`.
//! - Releases delivery locks between attempts during bounded offline/transient backoff, wakes on
//!   scheduled backoff timers and immediately when the delivery host returns online or updates its
//!   agent.
//! - Keeps the exact same stable order ID on uncertain replay (timeout / restart / transport
//!   error); advances to a fresh numbered step (`prepare-<n>` / `deliver-<n>`) ONLY on a settled
//!   transient failure (`ios_delivery.unavailable`, `ios_delivery.busy`,
//!   `ios_delivery.session_unavailable`).
//! - Chooses once per Operation what carries the unsigned archive to the delivery Mac
//!   ([`delivery_carrier`]) and records it before staging, so no retry, replay or restart switches it.
//! - Never silently re-signs or retries permanent failures, and never blocks or pauses Hub
//!   or fleet release automation.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::File;
use std::future::Future;
use std::io::Read as _;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use data_encoding::HEXLOWER;
use orbit_hub_core::bulk::{self, Carrier, Kind};
use orbit_hub_core::db::{
    self, Operation,
    activities::{self, NewActivity},
    idempotency::{self as idb, NewRecord},
    tools,
};
use orbit_hub_core::locks::{Key, ResourceKind};
use orbit_hub_core::macos_signing::{
    IosDeliveryNodeResolution, hub_caller, ios_delivery_node_hint_for,
    resolve_ios_delivery_node_for,
};
use orbit_hub_core::objects::{self, Place};
use orbit_hub_core::operations::{self, JobError, JobResult, Resumed, kinds};
use orbit_hub_core::presence::Transport;
use orbit_hub_core::release_pipelines::{
    PipelineIosDelivery, PipelineKind, ReleasePipeline, get_release_pipeline,
};
use orbit_proto::action;
use orbit_proto::ios_delivery::{
    IOS_DELIVERY_BULK_INPUT_CAPABILITY, IosDeliveryOrder, IosDeliveryReceipt, IosDeliveryStatus,
    IosObjectInput, MACOS_IOS_DELIVERY_CAPABILITY, MAX_UNSIGNED_ARCHIVE_BYTES, error_code,
    is_valid_device_alias, is_valid_release_id_for, is_valid_repository, release_id_for_target,
};
use orbit_proto::macos_signing::{
    MAX_ARCHIVE_ENTRIES, ObjectKey, Sha256Hex, TRANSFER_TIMEOUT, TargetId, is_valid_source_commit,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use tokio::sync::{Notify, watch};
use uuid::Uuid;

use super::macos_signing::auto as macos_auto;
use crate::AppState;
use crate::github::GitHubError;
use crate::github::release::{
    CHECK_TIMEOUT, CiPipelineContract, DEFAULT_CHECK, Settings as ReleaseSettings,
    signing::{
        ArtifactDownloadError, DownloadedArtifactZip, PipelineRevalidation, ProductDiscovery,
        SigningInspection, SigningSettledWatermarks, SigningVerificationError, SigningWatermark,
        VerifiedCiSigningInput,
    },
};

/// Audit command recorded in `activities` for automated iOS device delivery events.
pub(crate) const AUDIT_COMMAND: &str = "hub:auto-ios-delivery:reconcile";

/// Audit path recorded alongside [`AUDIT_COMMAND`].
const AUDIT_PATH: &str = "/api/v1/hub/release-automation";

/// Bounded retry delay when GitHub CI inspection fails transiently under webhook-driven release
/// automation.
pub(crate) const INSPECT_RETRY_BACKOFF: Duration = Duration::from_secs(60);

/// Default minimum coalescing cooldown after the last successful iOS delivery (15 minutes).
///
/// First-ever installs (no prior succeeded `macos.ios_delivery` operation for this pipeline) skip
/// this cooldown and proceed after burst debounce.
pub(crate) const DEFAULT_DELIVERY_COOLDOWN: Duration = Duration::from_secs(15 * 60);

/// Default burst debounce window after first observing a brand-new verified commit before starting
/// preparation on the delivery Mac (2 minutes).
pub(crate) const DEFAULT_BURST_DEBOUNCE: Duration = Duration::from_secs(2 * 60);

/// Default maximum cumulative burst-debounce wait before admitting the latest verified commit even
/// under continuous back-to-back merges (6 minutes).
pub(crate) const DEFAULT_BURST_DEBOUNCE_MAX_WAIT: Duration = Duration::from_secs(6 * 60);

/// Error code settled when a strictly newer verified commit supersedes an open older one.
pub(crate) const ERROR_SUPERSEDED: &str = "ios_delivery.superseded";

/// Error code settled when the delivery host returns a malformed or mismatched receipt.
pub(crate) const ERROR_BAD_RECEIPT: &str = "ios_delivery.bad_receipt";

/// Error code settled when nothing can bring the unsigned archive to the delivery Mac, or no longer
/// what the delivery chose for it.
pub(crate) const ERROR_CARRIER_UNAVAILABLE: &str = "ios_delivery.carrier_unavailable";

/// Step key recorded in `operation_steps` with the [`Carrier`] of the unsigned archive, before anything
/// is staged on it.
const STEP_CARRIER: &str = "carrier";

/// Step key recorded in `operation_steps` once `phase = "prepare"` succeeds.
const STEP_PREPARED: &str = "prepared";

/// Step key recorded in `operation_steps` once `phase = "deliver"` succeeds.
const STEP_DELIVERED: &str = "delivered";

/// Error code returned by the agent's `at_most_once` journal when an order started and the agent
/// restarted before storing a receipt.
const AGENT_INTERRUPTED_CODE: &str = orbit_hub_core::operations::interrupt::CODE;

/// Step key bounding `deliver` worker-ledger recovery after an agent-reported
/// `operation.interrupted` receipt to at most one recovery probe.
const STEP_DELIVER_INTERRUPTED_RECOVERY: &str = "deliver-interrupted-recovery";

/// Local ZIP file header magic (`PK\x03\x04`).
const ZIP_LOCAL_HEADER_MAGIC: [u8; 4] = *b"PK\x03\x04";

/// Maximum total uncompressed bytes accepted across all entries in an inner unsigned iOS `.app`
/// ZIP (512 MiB, matching the delivery agent's cap).
const MAX_IOS_INNER_UNCOMPRESSED_BYTES: u64 = 512 * 1024 * 1024;

/// Bounded timeout for deleting a staged iOS input object from its carrier.
const OBJECT_CLEANUP_TIMEOUT: Duration = Duration::from_secs(30);

/// Maximum consecutive failed delivery attempts recorded on a `manager = "orbit"` Tool row for
/// the same commit before automatic retries stop until a newer commit arrives or `force = true`.
pub(crate) const MAX_TOOL_DELIVERY_ATTEMPTS: u32 = 3;

/// Process-local wake signal so open iOS delivery jobs in backoff recheck immediately when
/// automation sees a newer commit or resumes.
static IOS_DELIVERY_WAKE: OnceLock<Arc<Notify>> = OnceLock::new();

pub(crate) fn ios_delivery_wake() -> &'static Arc<Notify> {
    IOS_DELIVERY_WAKE.get_or_init(|| Arc::new(Notify::new()))
}

/// Process-local set of `tools.id` rows queued for an explicit per-tool force-reconcile (from
/// `POST /tools/{id}/update` or retrying a failed row on `POST /tools`). Scoped strictly to those
/// tool IDs so unrelated pinned or up-to-date devices are never overwritten.
static IOS_FORCE_TOOL_IDS: OnceLock<Mutex<BTreeSet<i64>>> = OnceLock::new();

fn global_force_tool_ids() -> &'static Mutex<BTreeSet<i64>> {
    IOS_FORCE_TOOL_IDS.get_or_init(|| Mutex::new(BTreeSet::new()))
}

/// Wakes iOS/iPadOS delivery reconciliation immediately, optionally queuing `force_tool_id` so
/// only that specific Tool row bypasses pin, cooldown, burst debounce, and failure backoff on the
/// next reconciliation pass.
pub(crate) fn wake_reconcile(force_tool_id: Option<i64>) {
    if let Some(tool_id) = force_tool_id {
        global_force_tool_ids()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(tool_id);
    }
    ios_delivery_wake().notify_one();
    laravel::task::spawn(async {
        super::automation::wake().await;
    });
}

/// Re-enqueues per-tool force-reconcile IDs (e.g. when a repo group's GitHub CI inspection fails
/// transiently) so explicit force-update requests are never dropped on retry.
pub(crate) fn requeue_force_tool_ids(ids: impl IntoIterator<Item = i64>) {
    let mut guard = global_force_tool_ids()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    guard.extend(ids);
}

/// Consumes all pending per-tool force-reconcile IDs for the pass about to run.
pub(crate) fn take_force_tool_ids() -> BTreeSet<i64> {
    let mut guard = global_force_tool_ids()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    std::mem::take(&mut *guard)
}

/// Per-`(pipeline_id, device_alias)` burst-debounce key so multiple enrolled devices never clobber
/// each other's debounce windows.
pub(crate) type DebounceKey = (String, String);

/// Process-local per-`(pipeline_id, device_alias)` burst-debounce tracker shared by background
/// [`reconcile_pipelines`] calls.
static IOS_DELIVERY_DEBOUNCE: OnceLock<Mutex<BTreeMap<DebounceKey, DebounceState>>> =
    OnceLock::new();

fn global_debounce_states() -> &'static Mutex<BTreeMap<DebounceKey, DebounceState>> {
    IOS_DELIVERY_DEBOUNCE.get_or_init(|| Mutex::new(BTreeMap::new()))
}

fn clear_pipeline_debounce(map: &Mutex<BTreeMap<DebounceKey, DebounceState>>, pipeline_id: &str) {
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    for ((pipe, _), state) in guard.iter_mut() {
        if pipe == pipeline_id {
            state.clear();
        }
    }
}

fn clear_device_debounce(
    map: &Mutex<BTreeMap<DebounceKey, DebounceState>>,
    pipeline_id: &str,
    device_alias: &str,
) {
    let mut guard = map.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(state) = guard.get_mut(&(pipeline_id.to_owned(), device_alias.to_owned())) {
        state.clear();
    }
}

/// Coalescing timing controls for automated iOS device delivery admission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct IosDeliveryTiming {
    /// Minimum cooldown after the last successful delivery for this pipeline before starting a
    /// newer build.
    pub cooldown: Duration,
    /// Burst debounce window after observing a brand-new verified commit before starting work on
    /// the delivery Mac.
    pub burst_debounce: Duration,
    /// Upper bound on cumulative burst-debounce resets so continuous merges cannot starve delivery
    /// forever.
    pub burst_debounce_max_wait: Duration,
}

impl IosDeliveryTiming {
    #[must_use]
    pub(crate) fn from_config(cfg: &PipelineIosDelivery) -> Self {
        Self {
            cooldown: Duration::from_secs(cfg.cooldown_secs),
            burst_debounce: Duration::from_secs(cfg.debounce_secs),
            burst_debounce_max_wait: Duration::from_secs(cfg.debounce_max_wait_secs),
        }
    }
}

impl Default for IosDeliveryTiming {
    fn default() -> Self {
        Self {
            cooldown: DEFAULT_DELIVERY_COOLDOWN,
            burst_debounce: DEFAULT_BURST_DEBOUNCE,
            burst_debounce_max_wait: DEFAULT_BURST_DEBOUNCE_MAX_WAIT,
        }
    }
}

/// In-memory burst-debounce state tracking the current contiguous burst of un-admitted commits for
/// one pipeline.
#[derive(Debug, Default)]
pub(crate) struct DebounceState {
    burst_started_at: Option<tokio::time::Instant>,
    pending_commit: Option<String>,
    commit_first_seen_at: Option<tokio::time::Instant>,
}

impl DebounceState {
    /// Records observation of `commit` at `now` and returns the debounce deadline if admission
    /// should still wait for burst settling, or `None` once the debounce or max-wait cap elapsed.
    fn observe(
        &mut self,
        commit: &str,
        now: tokio::time::Instant,
        timing: IosDeliveryTiming,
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

/// Options controlling iOS delivery reconciliation timing, test clocks, and explicit `force`
/// bypass.
#[derive(Debug, Default)]
pub(crate) struct IosDeliveryReconcileOptions<'a> {
    /// Optional timing override for tests; when `None`, uses each pipeline's configured
    /// `ios_delivery.{cooldown_secs, debounce_secs, debounce_max_wait_secs}`.
    pub timing_override: Option<IosDeliveryTiming>,
    /// When `true`, bypasses pin, cooldown, burst debounce, and backoff globally (used in legacy
    /// mode and tests). Production API force-updates scope force per tool via [`Self::force_tool_ids`].
    pub force: bool,
    /// Specific `tools.id` rows that should bypass pin, up-to-date short-circuit, cooldown, burst
    /// debounce, and failure backoff during this pass without affecting any other device or pipeline.
    pub force_tool_ids: BTreeSet<i64>,
    /// Fixed UTC clock for deterministic tests; `None` samples `Utc::now()`.
    pub now_utc: Option<DateTime<Utc>>,
    /// Fixed monotonic instant for deterministic tests; `None` samples
    /// `tokio::time::Instant::now()`.
    pub now_instant: Option<tokio::time::Instant>,
    /// Optional isolated per-`(pipeline_id, device_alias)` burst-debounce map for deterministic
    /// tests; `None` uses the process-wide [`IOS_DELIVERY_DEBOUNCE`] tracker.
    pub debounce_states: Option<&'a Mutex<BTreeMap<DebounceKey, DebounceState>>>,
}

impl IosDeliveryReconcileOptions<'_> {
    fn current_utc(&self) -> DateTime<Utc> {
        self.now_utc.unwrap_or_else(Utc::now)
    }

    fn current_instant(&self) -> tokio::time::Instant {
        self.now_instant.unwrap_or_else(tokio::time::Instant::now)
    }

    fn timing_for(&self, cfg: &PipelineIosDelivery) -> IosDeliveryTiming {
        self.timing_override
            .unwrap_or_else(|| IosDeliveryTiming::from_config(cfg))
    }

    fn is_forced_for(&self, tool_id: i64) -> bool {
        self.force || self.force_tool_ids.contains(&tool_id)
    }
}

/// Exclusive in-process lock key held ONLY while an iOS delivery order is actively dispatched to
/// `node`.
///
/// Uses `ResourceKind::MacosSigning` scoped to `node`. Claimed atomically together with
/// [`delivery_node_lock_key`] during active phase dispatch and released immediately between
/// attempts so `node` can update its agent between phases/retries without interrupting an in-flight
/// build or delivery.
#[must_use]
pub(crate) fn delivery_lock_key(node: &str) -> Key {
    Key::new(ResourceKind::MacosSigning, node)
}

/// Exclusive `Node` lock key for `node` claimed atomically alongside [`delivery_lock_key`] only
/// during active `prepare` / `deliver` dispatch so fleet `tool.update` never restarts the delivery
/// host's agent mid-phase while leaving unrelated fleet work unblocked.
pub(crate) async fn delivery_node_lock_key(node: &str) -> db::Result<Key> {
    Ok(Key::node(db::node_ids::require(node).await?))
}

/// Canonical durable idempotency key for one legacy single-alias iOS delivery
/// (`auto:ios:<pipeline_id>:<commit>`).
#[must_use]
pub(crate) fn idempotency_key(pipeline_id: &str, source_commit: &str) -> String {
    format!("auto:ios:{pipeline_id}:{source_commit}")
}

/// Canonical durable idempotency key for one tools-enrolled per-device iOS delivery
/// (`auto:ios:<pipeline_id>:<device_alias>:<commit>`).
#[must_use]
pub(crate) fn device_idempotency_key(
    pipeline_id: &str,
    device_alias: &str,
    source_commit: &str,
) -> String {
    format!("auto:ios:{pipeline_id}:{device_alias}:{source_commit}")
}

/// Bounded backoff and retry limits for offline/transient iOS delivery waits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct IosDeliveryBackoff {
    /// Initial delay after the first transient or offline wait.
    pub initial: Duration,
    /// Maximum capped delay between scheduled wake probes.
    pub max: Duration,
    /// Maximum settled transient attempts (`ios_delivery.unavailable`, `ios_delivery.busy`,
    /// `ios_delivery.session_unavailable`) permitted per phase before settling failed.
    pub max_transient_attempts: u32,
    /// Maximum consecutive uncertain transport/timeout replays per step before settling failed.
    pub max_uncertain_replays: u32,
}

impl Default for IosDeliveryBackoff {
    fn default() -> Self {
        Self {
            initial: Duration::from_secs(30),
            max: Duration::from_secs(15 * 60),
            max_transient_attempts: 288,
            max_uncertain_replays: 16,
        }
    }
}

impl IosDeliveryBackoff {
    /// Computes bounded exponential backoff delay for `wait_index` (`0` -> `initial`, doubling up
    /// to `max`).
    #[must_use]
    pub(crate) fn delay_for(self, wait_index: u32) -> Duration {
        let factor = 1_u32.checked_shl(wait_index.min(10)).unwrap_or(u32::MAX);
        self.initial.saturating_mul(factor).min(self.max)
    }
}

/// Typed durable Operation input stored in `operations.params` for `macos.ios_delivery`.
///
/// Contains only opaque pipeline/target/device identifiers and canonical CI provenance metadata,
/// with zero paths, Team IDs, UDIDs, secrets, or personal data.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct IosOperationInput {
    pub pipeline_id: String,
    pub target_id: TargetId,
    pub device_alias: String,
    pub repository: String,
    pub release_id: String,
    pub source_commit: String,
    pub ci_run_id: u64,
    pub ci_run_attempt: u32,
    pub ci_artifact_id: u64,
    pub idempotency_key: String,
    pub target_agent_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_node: Option<String>,
    /// Enrolled `ios`/`ipados` node name (`tools.node`) when driven by a `manager = "orbit"` Tool
    /// row. Omitted in legacy single-alias mode for backwards compatibility.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_node: Option<String>,
    /// Canonical `tools.package` slug when driven by a `manager = "orbit"` Tool row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package: Option<String>,
    /// Enrolled `tools.id` primary key when driven by a `manager = "orbit"` Tool row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_id: Option<i64>,
    /// Whether this operation was admitted via an explicit force-reconcile (allows re-delivering
    /// the current commit even if previously succeeded on this device).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub force: bool,
}

impl IosOperationInput {
    pub(crate) fn from_candidate(
        pipeline: &ReleasePipeline,
        ios_cfg: &PipelineIosDelivery,
        candidate: &VerifiedCiSigningInput,
        target_agent_sha: Option<String>,
    ) -> Result<Self, String> {
        Self::build(
            pipeline,
            ios_cfg,
            candidate,
            ios_cfg.device_alias.clone(),
            idempotency_key(pipeline.id.as_str(), &candidate.source_commit),
            target_agent_sha,
            None,
            None,
            None,
            false,
        )
    }

    pub(crate) fn from_enrolled_tool(
        pipeline: &ReleasePipeline,
        ios_cfg: &PipelineIosDelivery,
        candidate: &VerifiedCiSigningInput,
        tool: &tools::Tool,
        target_agent_sha: Option<String>,
        force: bool,
    ) -> Result<Self, String> {
        Self::build(
            pipeline,
            ios_cfg,
            candidate,
            tool.node.clone(),
            device_idempotency_key(pipeline.id.as_str(), &tool.node, &candidate.source_commit),
            target_agent_sha,
            Some(tool.node.clone()),
            Some(tool.package.clone()),
            Some(tool.id),
            force,
        )
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "shared validated builder for legacy and tools-enrolled iOS delivery inputs"
    )]
    fn build(
        pipeline: &ReleasePipeline,
        ios_cfg: &PipelineIosDelivery,
        candidate: &VerifiedCiSigningInput,
        device_alias: String,
        idempotency_key: String,
        target_agent_sha: Option<String>,
        device_node: Option<String>,
        package: Option<String>,
        tool_id: Option<i64>,
        force: bool,
    ) -> Result<Self, String> {
        if pipeline.kind != PipelineKind::IosDevice {
            return Err(format!(
                "expected ios_device pipeline, got {}",
                pipeline.kind.as_str()
            ));
        }
        if candidate.pipeline_id != pipeline.id.as_str() {
            return Err(format!(
                "candidate pipeline_id {:?} does not match pipeline {:?}",
                candidate.pipeline_id,
                pipeline.id.as_str()
            ));
        }
        if !candidate
            .repository
            .eq_ignore_ascii_case(&pipeline.source.repository)
        {
            return Err(format!(
                "candidate repository {:?} does not match pipeline repository {:?}",
                candidate.repository, pipeline.source.repository
            ));
        }
        let release_id = release_id_for_target(&ios_cfg.target_id, &candidate.source_commit)
            .ok_or_else(|| {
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
            pipeline_id: pipeline.id.as_str().to_owned(),
            target_id: ios_cfg.target_id.clone(),
            device_alias,
            repository: pipeline.source.repository.clone(),
            release_id,
            source_commit: candidate.source_commit.clone(),
            ci_run_id,
            ci_run_attempt: candidate.run_attempt,
            ci_artifact_id,
            idempotency_key,
            target_agent_sha,
            target_node: None,
            device_node,
            package,
            tool_id,
            force,
        };
        input.validate()?;
        Ok(input)
    }

    pub(crate) fn validate(&self) -> Result<(), String> {
        TargetId::parse(&self.pipeline_id)
            .ok_or_else(|| format!("invalid pipeline_id {:?}", self.pipeline_id))?;
        self.target_id.validate()?;
        if !is_valid_device_alias(&self.device_alias) {
            return Err(format!("invalid device_alias {:?}", self.device_alias));
        }
        if !is_valid_repository(&self.repository) {
            return Err(format!("invalid repository {:?}", self.repository));
        }
        if !is_valid_source_commit(&self.source_commit) {
            return Err(
                "source_commit must be a 40-character lowercase hexadecimal Git SHA".into(),
            );
        }
        if !is_valid_release_id_for(&self.release_id, &self.target_id, &self.source_commit) {
            return Err(format!(
                "release_id {:?} must match {}-{}",
                self.release_id, self.target_id, self.source_commit
            ));
        }
        if self.ci_run_id == 0 || self.ci_run_attempt == 0 || self.ci_artifact_id == 0 {
            return Err("ci_run_id, ci_run_attempt, and ci_artifact_id must be positive".into());
        }
        let expected_key = if let Some(device_node) = self.device_node.as_deref() {
            if device_node != self.device_alias {
                return Err(format!(
                    "device_node {:?} must match device_alias {:?}",
                    device_node, self.device_alias
                ));
            }
            if self.package.as_deref().is_none_or(|p| p.trim().is_empty()) {
                return Err("package is required when device_node is set".into());
            }
            device_idempotency_key(&self.pipeline_id, &self.device_alias, &self.source_commit)
        } else {
            if self.package.is_some() || self.tool_id.is_some() {
                return Err("package and tool_id require device_node".into());
            }
            idempotency_key(&self.pipeline_id, &self.source_commit)
        };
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
    target_id: TargetId,
    device_alias: String,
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
/// returned as the settled `macos.ios_delivery` Operation result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct DeliveredStepRecord {
    pub pipeline_id: String,
    pub target_id: TargetId,
    pub device_alias: String,
    pub release_id: String,
    pub source_commit: String,
    pub ci_run_id: u64,
    pub ci_run_attempt: u32,
    pub marketing_version: String,
    pub build_number: String,
    pub unsigned_sha256: Sha256Hex,
    pub evidence_sha256: Sha256Hex,
    pub unsigned_bytes: u64,
    pub status: IosDeliveryStatus,
    pub signed_sha256: Option<Sha256Hex>,
    pub app_launched: bool,
    pub attempt: u32,
}

/// Readiness posture of a physical macOS delivery host before dispatching an iOS delivery order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DeliveryHostReadiness {
    /// Delivery host is registered, online, idle, advertising `(target_id, device_alias)`, and
    /// running the fresh deployed agent build.
    Ready,
    /// Delivery host is not registered in this fleet.
    NotRegistered,
    /// Delivery host is not a managed macOS agent node.
    HostRefused(String),
    /// Delivery host is offline or has not yet reported its seal key.
    Offline(String),
    /// Delivery host currently has an active node operation (e.g. `tool.update`).
    BusyNode,
    /// Delivery host currently holds the scoped iOS delivery / signing lock.
    BusyDelivery,
    /// Delivery host is running an unmanaged or older `orbit-agent` build or has not yet
    /// advertised `macos.ios_delivery` for `(target_id, device_alias)`.
    AgentOutdated(String),
}

/// Checks whether the target physical macOS iOS delivery host is ready to receive a sealed
/// `macos.ios_delivery` order without racing an agent update or dispatching to an older build.
pub(crate) async fn check_delivery_host_ready(
    app_state: &AppState,
    delivery_node: &str,
    target_id: &str,
    device_alias: &str,
    expected_agent_sha: Option<&str>,
) -> db::Result<DeliveryHostReadiness> {
    let Some(node) = db::get_node(delivery_node).await? else {
        return Ok(DeliveryHostReadiness::NotRegistered);
    };
    if node.platform != "macos" || !node.agent {
        return Ok(DeliveryHostReadiness::HostRefused(format!(
            "iOS delivery host {delivery_node} is not a managed macOS agent node"
        )));
    }
    if node.seal_key.is_none() || !app_state.presence.is_online(delivery_node) {
        return Ok(DeliveryHostReadiness::Offline(format!(
            "iOS delivery host {delivery_node} is offline or unkeyed"
        )));
    }
    if app_state
        .locks
        .held(&delivery_node_lock_key(delivery_node).await?)
        || db::has_running_node_operation(delivery_node).await?
    {
        return Ok(DeliveryHostReadiness::BusyNode);
    }
    if app_state.locks.held(&delivery_lock_key(delivery_node)) {
        return Ok(DeliveryHostReadiness::BusyDelivery);
    }

    let heartbeat = app_state.presence.online_agent(delivery_node);
    let running_sha = heartbeat
        .as_ref()
        .and_then(|hb| hb.runtime_version.as_deref())
        .filter(|sha| is_valid_source_commit(sha));
    let tool = tools::find(delivery_node, tools::ORBIT_MANAGER, tools::AGENT_PACKAGE).await?;

    let Some(running) = running_sha else {
        return Ok(DeliveryHostReadiness::AgentOutdated(format!(
            "waiting for {delivery_node} to report a deployed orbit-agent release runtime_version"
        )));
    };
    let Some(tool) = tool else {
        return Ok(DeliveryHostReadiness::AgentOutdated(format!(
            "waiting for {delivery_node} managed orbit-agent tool registration"
        )));
    };
    let tool_converged = tool.release.is_some()
        && tool.installed_version.as_deref() == Some(running)
        && tool.desired_version.as_deref() == Some(running);
    if !tool_converged {
        return Ok(DeliveryHostReadiness::AgentOutdated(format!(
            "waiting for {delivery_node} orbit-agent tool convergence (running={running}, installed={:?}, desired={:?})",
            tool.installed_version, tool.desired_version
        )));
    }
    if let Some(expected) = expected_agent_sha
        && running != expected
    {
        return Ok(DeliveryHostReadiness::AgentOutdated(format!(
            "waiting for {delivery_node} orbit-agent update to {expected} (running={running})"
        )));
    }
    let known = app_state.node_states.known_roles(delivery_node);
    let advertises_target = known.supports(MACOS_IOS_DELIVERY_CAPABILITY)
        && known
            .ios_delivery_targets
            .get(target_id)
            .is_some_and(|aliases| aliases.iter().any(|alias| alias == device_alias));
    if !advertises_target {
        return Ok(DeliveryHostReadiness::AgentOutdated(format!(
            "waiting for {delivery_node} orbit-agent to advertise {MACOS_IOS_DELIVERY_CAPABILITY} for target {target_id:?} device {device_alias:?}"
        )));
    }

    Ok(DeliveryHostReadiness::Ready)
}

/// Returns the newest succeeded `macos.ios_delivery` `(source_commit, ci_run_id, ci_run_attempt)`
/// watermark for `pipeline_id` so CI discovery can stop scanning already-delivered history.
pub(crate) async fn settled_watermark(pipeline_id: &str) -> db::Result<Option<SigningWatermark>> {
    let row = db::sql(
        "SELECT json_extract(params, '$.source_commit'),
                json_extract(params, '$.ci_run_id'),
                json_extract(params, '$.ci_run_attempt')
         FROM operations
         WHERE kind = ?1
           AND status = 'succeeded'
           AND json_extract(params, '$.pipeline_id') = ?2
         ORDER BY rowid DESC LIMIT 1",
    )?
    .bind(kinds::MACOS_IOS_DELIVERY)
    .bind(pipeline_id)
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

/// Lists enrolled `ios`/`ipados` `manager = "orbit"` Tool rows matching `pipeline`, deduplicated
/// deterministically by node name (preferring exact `effective_package()` matches first).
async fn enrolled_ios_tools_for_pipeline(
    pipeline: &ReleasePipeline,
    ios_cfg: &PipelineIosDelivery,
) -> db::Result<Vec<tools::Tool>> {
    let canonical = pipeline.effective_package();
    let candidates = [canonical, pipeline.id.as_str(), ios_cfg.target_id.as_str()];
    let rows = tools::list_orbit_ios_apps_for_packages(&candidates).await?;
    let mut by_node: BTreeMap<String, tools::Tool> = BTreeMap::new();
    for tool in rows {
        let replace = match by_node.get(&tool.node) {
            None => true,
            Some(existing) => existing.package != canonical && tool.package == canonical,
        };
        if replace {
            by_node.insert(tool.node.clone(), tool);
        }
    }
    Ok(by_node.into_values().collect())
}

/// Returns the subset of `force_tool_ids` currently enrolled on any pipeline in `pipelines`.
pub(crate) async fn matching_force_tool_ids(
    pipelines: &[ReleasePipeline],
    force_tool_ids: &BTreeSet<i64>,
) -> db::Result<BTreeSet<i64>> {
    if force_tool_ids.is_empty() {
        return Ok(BTreeSet::new());
    }
    let mut matched = BTreeSet::new();
    for pipeline in pipelines {
        let Some(ios_cfg) = pipeline.ios_delivery.as_ref() else {
            continue;
        };
        for tool in enrolled_ios_tools_for_pipeline(pipeline, ios_cfg).await? {
            if force_tool_ids.contains(&tool.id) {
                matched.insert(tool.id);
            }
        }
    }
    Ok(matched)
}

/// Queries SQLite for each iOS pipeline's newest settled watermark, omitting the watermark
/// whenever `force == true`, a pipeline has an enrolled tool in `force_tool_ids`, or any
/// non-pinned enrolled `ios`/`ipados` device has not yet converged onto that commit.
pub(crate) async fn settled_watermarks_for_pipelines(
    pipelines: &[ReleasePipeline],
    force_tool_ids: &BTreeSet<i64>,
    force: bool,
) -> db::Result<SigningSettledWatermarks> {
    let mut watermarks = SigningSettledWatermarks::new();
    if force {
        return Ok(watermarks);
    }
    for pipeline in pipelines {
        let Some(wm) = settled_watermark(pipeline.id.as_str()).await? else {
            continue;
        };
        if let Some(ios_cfg) = pipeline.ios_delivery.as_ref() {
            let enrolled = enrolled_ios_tools_for_pipeline(pipeline, ios_cfg).await?;
            if !enrolled.is_empty() {
                let needs_wm_or_older = enrolled.iter().any(|t| {
                    if force_tool_ids.contains(&t.id) {
                        return true;
                    }
                    if t.pinned && t.installed_version.is_some() {
                        return false;
                    }
                    if t.status == "installed"
                        && t.installed_version.as_deref() == Some(wm.source_commit.as_str())
                    {
                        return false;
                    }
                    if t.status == "failed"
                        && t.desired_version.as_deref() == Some(wm.source_commit.as_str())
                    {
                        return false;
                    }
                    true
                });
                if needs_wm_or_older {
                    continue;
                }
            }
        }
        watermarks.insert(pipeline.id.as_str().to_owned(), wm);
    }
    Ok(watermarks)
}

/// Outcome of one non-blocking iOS delivery reconciliation pass inside `automation::tick`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct IosDeliveryReconcileOutcome {
    /// Durable background `macos.ios_delivery` Operations admitted and started during this pass.
    pub started: Vec<Uuid>,
    /// Earliest coalescing cooldown/debounce or transient inspection retry deadline across
    /// reconciled pipelines, if any pipeline is waiting to recheck.
    pub retry_after: Option<tokio::time::Instant>,
}

impl IosDeliveryReconcileOutcome {
    #[must_use]
    pub(crate) fn idle() -> Self {
        Self::default()
    }

    #[must_use]
    pub(crate) fn retry_after(deadline: tokio::time::Instant) -> Self {
        Self {
            started: Vec::new(),
            retry_after: Some(deadline),
        }
    }

    pub(crate) fn merge(&mut self, other: Self) {
        self.started.extend(other.started);
        self.retry_after = match (self.retry_after, other.retry_after) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
    }
}

/// Reconciles one group of enabled `kind == PipelineKind::IosDevice` pipelines sharing a CI
/// `inspection` without ever blocking Hub releases, fleet rollouts, or macOS signing.
pub(crate) async fn reconcile_pipelines<G, GF>(
    app_state: &AppState,
    target_agent_sha: Option<&str>,
    pipelines: &[&ReleasePipeline],
    inspection: &SigningInspection,
    options: &IosDeliveryReconcileOptions<'_>,
    mut gate_open: G,
) -> db::Result<IosDeliveryReconcileOutcome>
where
    G: FnMut() -> GF + Send,
    GF: Future<Output = db::Result<bool>> + Send,
{
    let mut overall = IosDeliveryReconcileOutcome::idle();
    for pipeline in pipelines {
        if !pipeline.enabled || pipeline.kind != PipelineKind::IosDevice {
            continue;
        }
        let outcome = Box::pin(reconcile_single_pipeline(
            app_state,
            target_agent_sha,
            pipeline,
            inspection,
            options,
            &mut gate_open,
        ))
        .await;
        match outcome {
            Ok(part) => overall.merge(part),
            Err(err) => {
                tracing::error!(
                    pipeline = %pipeline.id,
                    %err,
                    "iOS device delivery reconciliation failed for pipeline; continuing other pipelines"
                );
            }
        }
    }
    Ok(overall)
}

async fn reconcile_single_pipeline<G, GF>(
    app_state: &AppState,
    target_agent_sha: Option<&str>,
    pipeline: &ReleasePipeline,
    inspection: &SigningInspection,
    options: &IosDeliveryReconcileOptions<'_>,
    gate_open: &mut G,
) -> db::Result<IosDeliveryReconcileOutcome>
where
    G: FnMut() -> GF + Send,
    GF: Future<Output = db::Result<bool>> + Send,
{
    if !gate_open().await? {
        return Ok(IosDeliveryReconcileOutcome::idle());
    }

    let Some(ios_cfg) = pipeline.ios_delivery.as_ref() else {
        return Ok(IosDeliveryReconcileOutcome::idle());
    };
    let pipeline_id = pipeline.id.as_str();
    let target_id = ios_cfg.target_id.as_str();

    let debounce_map: &Mutex<BTreeMap<DebounceKey, DebounceState>> = match options.debounce_states {
        Some(states) => states,
        None => global_debounce_states(),
    };

    let candidate = match inspection.get(pipeline_id) {
        ProductDiscovery::None => {
            clear_pipeline_debounce(debounce_map, pipeline_id);
            return Ok(IosDeliveryReconcileOutcome::idle());
        }
        ProductDiscovery::Rejected(err) => {
            clear_pipeline_debounce(debounce_map, pipeline_id);
            let target_node = ios_delivery_node_hint_for(
                app_state,
                target_id,
                &ios_cfg.device_alias,
                &ios_cfg.node_selector,
            );
            record_rejection_if_new(pipeline, ios_cfg, target_node.as_deref(), err).await?;
            return Ok(IosDeliveryReconcileOutcome::idle());
        }
        ProductDiscovery::Candidate(candidate) => candidate,
    };

    let enrolled_tools = enrolled_ios_tools_for_pipeline(pipeline, ios_cfg).await?;
    if enrolled_tools.is_empty() {
        return Box::pin(reconcile_legacy_pipeline(
            app_state,
            target_agent_sha,
            pipeline,
            ios_cfg,
            candidate,
            inspection,
            options,
            debounce_map,
            gate_open,
        ))
        .await;
    }

    let hub = match hub_caller(app_state).await {
        Ok(caller) => caller,
        Err(err) => {
            record_audit_if_new(
                pipeline,
                ios_cfg,
                &ios_cfg.device_alias,
                None,
                candidate,
                &idempotency_key(pipeline_id, &candidate.source_commit),
                "failed",
                "failed",
                Some(err.code()),
                Some(&err.to_string()),
                None,
            )
            .await?;
            return Ok(IosDeliveryReconcileOutcome::idle());
        }
    };

    let mut overall = IosDeliveryReconcileOutcome::idle();
    for tool in enrolled_tools {
        let part = Box::pin(reconcile_enrolled_device(
            app_state,
            target_agent_sha,
            pipeline,
            ios_cfg,
            candidate,
            inspection,
            &hub.idempotency_scope,
            &tool,
            options,
            debounce_map,
            gate_open,
        ))
        .await?;
        overall.merge(part);
    }
    Ok(overall)
}

/// Returns `true` when an ended `macos.ios_delivery` Operation referenced by an idempotency key
/// represents a terminal failure that should block automatic non-forced re-admission on the same
/// commit. `Cancelled`, `operation.interrupted`, and `ios_delivery.superseded` outcomes are
/// explicitly non-terminal so the next reconcile pass can re-admit cleanly without wedging the
/// device.
fn is_terminal_idempotent_failure(op: &Operation, tool: &tools::Tool) -> bool {
    op.status == db::Status::Failed
        && !matches!(
            op.error_code.as_deref(),
            Some(AGENT_INTERRUPTED_CODE) | Some(ERROR_SUPERSEDED)
        )
        && tool.status == "failed"
}

#[expect(
    clippy::too_many_arguments,
    reason = "per-device tools-enrolled iOS delivery reconciliation threads pipeline, candidate, tool, clock, and debounce state"
)]
async fn reconcile_enrolled_device<G, GF>(
    app_state: &AppState,
    target_agent_sha: Option<&str>,
    pipeline: &ReleasePipeline,
    ios_cfg: &PipelineIosDelivery,
    candidate: &VerifiedCiSigningInput,
    inspection: &SigningInspection,
    idempotency_scope: &str,
    tool: &tools::Tool,
    options: &IosDeliveryReconcileOptions<'_>,
    debounce_map: &Mutex<BTreeMap<DebounceKey, DebounceState>>,
    gate_open: &mut G,
) -> db::Result<IosDeliveryReconcileOutcome>
where
    G: FnMut() -> GF + Send,
    GF: Future<Output = db::Result<bool>> + Send,
{
    if !gate_open().await? {
        return Ok(IosDeliveryReconcileOutcome::idle());
    }

    let pipeline_id = pipeline.id.as_str();
    let target_id = ios_cfg.target_id.as_str();
    let device_alias = tool.node.as_str();
    let commit = candidate.source_commit.as_str();
    let key = device_idempotency_key(pipeline_id, device_alias, commit);
    let now_utc = options.current_utc();
    let now_instant = options.current_instant();
    let forced = options.is_forced_for(tool.id);

    // 1. Check whether an operation for `(pipeline_id, device_alias)` is already in flight, or
    //    whether the tool row is stale (`installing`/`updating` with no open operation).
    if open_ios_delivery_operation_for_device(pipeline_id, device_alias)
        .await?
        .is_some()
    {
        ios_delivery_wake().notify_one();
        return Ok(IosDeliveryReconcileOutcome::idle());
    }
    let allow_reclaim_stale = matches!(tool.status.as_str(), "installing" | "updating");

    // 2. Skip cleanly when already installed at `commit` (unless forced for this tool).
    if !forced && tool.installed_version.as_deref() == Some(commit) {
        clear_device_debounce(debounce_map, pipeline_id, device_alias);
        return Ok(IosDeliveryReconcileOutcome::idle());
    }

    // 3. Pinned apps hold their installed version unless forced for this tool, while surfacing
    //    the newer verified commit in `available_version`.
    if !forced && tool.pinned && tool.installed_version.is_some() {
        clear_device_debounce(debounce_map, pipeline_id, device_alias);
        let _ = tools::mark_orbit_app_available(tool.id, commit, now_utc).await?;
        return Ok(IosDeliveryReconcileOutcome::idle());
    }

    // 4. Inspect deterministic per-device idempotency record `auto:ios:<pipeline>:<device>:<commit>`.
    //    Allow non-forced re-admission when the prior op ended `Cancelled`, `operation.interrupted`,
    //    or `ios_delivery.superseded` (`idb::store` uses `ON CONFLICT DO UPDATE`).
    if let Some(existing) = idb::find(idempotency_scope, action::MACOS_IOS_DELIVERY, &key).await?
        && let Some(op) = db::get_operation(existing.operation_id).await?
    {
        if op.status.is_open() {
            clear_device_debounce(debounce_map, pipeline_id, device_alias);
            ios_delivery_wake().notify_one();
            return Ok(IosDeliveryReconcileOutcome::idle());
        }
        if !forced {
            if op.status == db::Status::Succeeded {
                clear_device_debounce(debounce_map, pipeline_id, device_alias);
                if tool.installed_version.as_deref() != Some(commit) || tool.status != "installed" {
                    let _ = tools::mark_orbit_app_installed(tool.id, commit, None, false, now_utc)
                        .await?;
                }
                return Ok(IosDeliveryReconcileOutcome::idle());
            }
            if is_terminal_idempotent_failure(&op, tool) {
                clear_device_debounce(debounce_map, pipeline_id, device_alias);
                return Ok(IosDeliveryReconcileOutcome::idle());
            }
        }
    }

    // 5. Respect `tool.delivery_attempts` cap on the same commit until a newer commit arrives or
    //    this tool is explicitly forced.
    if !forced
        && tool.status == "failed"
        && tool.desired_version.as_deref() == Some(commit)
        && tool.delivery_attempts >= i64::from(MAX_TOOL_DELIVERY_ATTEMPTS)
    {
        clear_device_debounce(debounce_map, pipeline_id, device_alias);
        return Ok(IosDeliveryReconcileOutcome::idle());
    }

    // 6. Prevent older commits from superseding a newer delivered build on this device.
    if let Some(newer) = newer_or_equal_delivered_on_branch_for_device(
        pipeline_id,
        Some(device_alias),
        inspection,
        commit,
        forced,
    )
    .await?
    {
        clear_device_debounce(debounce_map, pipeline_id, device_alias);
        if newer == commit
            && (tool.installed_version.as_deref() != Some(commit) || tool.status != "installed")
        {
            let _ = tools::mark_orbit_app_installed(tool.id, commit, None, false, now_utc).await?;
            return Ok(IosDeliveryReconcileOutcome::idle());
        }
        let target_node_hint =
            ios_delivery_node_hint_for(app_state, target_id, device_alias, &ios_cfg.node_selector);
        record_audit_if_new(
            pipeline,
            ios_cfg,
            device_alias,
            target_node_hint.as_deref(),
            candidate,
            &key,
            "superseded",
            "succeeded",
            Some(ERROR_SUPERSEDED),
            Some(&format!(
                "skipping older iOS commit {commit} for pipeline {pipeline_id} device {device_alias} because {newer} was already delivered"
            )),
            None,
        )
        .await?;
        return Ok(IosDeliveryReconcileOutcome::idle());
    }

    // 7. Resolve the relay Mac advertising `(target_id, device_alias == node.name)`.
    //    If unavailable, skip/defer cleanly without marking the tool permanently failed or
    //    blocking other enrolled devices.
    let target_node_hint =
        ios_delivery_node_hint_for(app_state, target_id, device_alias, &ios_cfg.node_selector);
    let delivery_node = match resolve_ios_delivery_node_for(
        app_state,
        target_id,
        device_alias,
        &ios_cfg.node_selector,
    )
    .await?
    {
        IosDeliveryNodeResolution::Resolved(node_name) => node_name,
        IosDeliveryNodeResolution::NotAvailable(msg) => {
            tracing::debug!(
                pipeline = pipeline_id,
                target_id,
                device_alias,
                reason = %msg,
                "deferring enrolled iOS device while no matching managed macOS relay node advertises target"
            );
            if tool.installed_version.is_some() && tool.installed_version.as_deref() != Some(commit)
            {
                let _ = tools::mark_orbit_app_available(tool.id, commit, now_utc).await?;
            }
            return Ok(IosDeliveryReconcileOutcome::idle());
        }
        IosDeliveryNodeResolution::Ambiguous(msg) => {
            record_audit_if_new(
                pipeline,
                ios_cfg,
                device_alias,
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
            return Ok(IosDeliveryReconcileOutcome::idle());
        }
    };

    let Some(relay_node) = db::get_node(&delivery_node).await? else {
        return Ok(IosDeliveryReconcileOutcome::idle());
    };
    if relay_node.platform != "macos" || !relay_node.agent {
        record_audit_if_new(
            pipeline,
            ios_cfg,
            device_alias,
            Some(delivery_node.as_str()),
            candidate,
            &key,
            "failed",
            "failed",
            Some(error_code::HOST_REFUSED),
            Some(&format!(
                "iOS delivery host {delivery_node} is not a managed macOS agent node"
            )),
            None,
        )
        .await?;
        return Ok(IosDeliveryReconcileOutcome::idle());
    }

    let mut input = match IosOperationInput::from_enrolled_tool(
        pipeline,
        ios_cfg,
        candidate,
        tool,
        target_agent_sha.map(str::to_owned),
        forced,
    ) {
        Ok(input) => input,
        Err(msg) => {
            record_audit_if_new(
                pipeline,
                ios_cfg,
                device_alias,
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
            return Ok(IosDeliveryReconcileOutcome::idle());
        }
    };
    input.target_node = Some(delivery_node.clone());

    // 8. Coalescing cooldown & per-`(pipeline_id, device_alias)` burst debounce:
    //    bypassed on first-ever install (`tool.installed_version.is_none()`) or when forced.
    let timing = options.timing_for(ios_cfg);
    let first_install = tool.installed_version.is_none();
    if !forced && !first_install {
        let last_delivered_at = match tool.installed_at {
            Some(ts) => Some(ts),
            None => last_successful_delivery_at_for_device(pipeline_id, device_alias).await?,
        };
        let cooldown_wait =
            cooldown_deadline_from(last_delivered_at, now_utc, now_instant, timing.cooldown);
        let debounce_wait = {
            let mut map = debounce_map.lock().unwrap_or_else(|e| e.into_inner());
            map.entry((pipeline_id.to_owned(), device_alias.to_owned()))
                .or_default()
                .observe(commit, now_instant, timing)
        };
        let wait_until = match (cooldown_wait, debounce_wait) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        if let Some(deadline) = wait_until {
            let _ = tools::mark_orbit_app_available(tool.id, commit, now_utc).await?;
            tracing::debug!(
                pipeline = pipeline_id,
                device = device_alias,
                commit,
                cooldown_active = cooldown_wait.is_some(),
                debounce_active = debounce_wait.is_some(),
                wait_secs = deadline.saturating_duration_since(now_instant).as_secs(),
                "deferring enrolled iOS delivery inside per-device coalescing cooldown/debounce window"
            );
            return Ok(IosDeliveryReconcileOutcome::retry_after(deadline));
        }
    }

    if !gate_open().await? {
        return Ok(IosDeliveryReconcileOutcome::idle());
    }

    let input_json = serde_json::to_value(&input)
        .map_err(|err| laravel::Error::msg(format!("serialize IosOperationInput: {err}")))?;
    let fingerprint = format!("ios:{pipeline_id}:{device_alias}:{commit}");
    let admit_now = options.current_utc();
    let tool_id = tool.id;

    let admitted = Box::pin(db::transaction(async |_| {
        let Some(current_tool) = tools::get(tool_id).await? else {
            return Ok(AdmissionOutcome::AlreadyExists);
        };
        if let Some(existing) =
            idb::find(idempotency_scope, action::MACOS_IOS_DELIVERY, &key).await?
            && let Some(op) = db::get_operation(existing.operation_id).await?
        {
            if op.status.is_open() {
                return Ok(AdmissionOutcome::OtherOpen);
            }
            if !forced
                && (op.status == db::Status::Succeeded
                    || is_terminal_idempotent_failure(&op, &current_tool))
            {
                return Ok(AdmissionOutcome::AlreadyExists);
            }
        }
        if newer_or_equal_delivered_on_branch_for_device(
            pipeline_id,
            Some(device_alias),
            inspection,
            commit,
            forced,
        )
        .await?
        .is_some()
        {
            return Ok(AdmissionOutcome::AlreadyExists);
        }
        if open_ios_delivery_operation_for_device(pipeline_id, device_alias)
            .await?
            .is_some()
        {
            return Ok(AdmissionOutcome::OtherOpen);
        }
        if !forced && current_tool.installed_version.as_deref() == Some(commit) {
            return Ok(AdmissionOutcome::AlreadyExists);
        }
        if !forced && current_tool.pinned && current_tool.installed_version.is_some() {
            return Ok(AdmissionOutcome::AlreadyExists);
        }
        let claimed =
            tools::claim_orbit_app_delivery(tool_id, commit, allow_reclaim_stale, admit_now)
                .await?;
        if !claimed {
            return Ok(AdmissionOutcome::OtherOpen);
        }

        let op = operations::record(&delivery_node, kinds::MACOS_IOS_DELIVERY, input_json).await?;
        idb::store(
            &NewRecord {
                caller: idempotency_scope,
                scope: action::MACOS_IOS_DELIVERY,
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
            clear_device_debounce(debounce_map, pipeline_id, device_alias);
            Ok(IosDeliveryReconcileOutcome::idle())
        }
        AdmissionOutcome::OtherOpen => {
            ios_delivery_wake().notify_one();
            Ok(IosDeliveryReconcileOutcome::idle())
        }
        AdmissionOutcome::Admitted(op) => {
            clear_device_debounce(debounce_map, pipeline_id, device_alias);
            let op = *op;
            let op_id = op.id;
            operations::run(app_state, op, move |state| {
                run_ios_delivery_operation_live(state, op_id, input)
            });
            Ok(IosDeliveryReconcileOutcome {
                started: vec![op_id],
                retry_after: None,
            })
        }
    }
}

/// Backward-compatible legacy single-alias delivery path used when zero `ios`/`ipados`
/// `manager = "orbit"` Tool rows are enrolled for `pipeline`.
#[expect(
    clippy::too_many_arguments,
    reason = "legacy single-alias iOS delivery reconciliation threads pipeline, candidate, clock, and debounce state"
)]
async fn reconcile_legacy_pipeline<G, GF>(
    app_state: &AppState,
    target_agent_sha: Option<&str>,
    pipeline: &ReleasePipeline,
    ios_cfg: &PipelineIosDelivery,
    candidate: &VerifiedCiSigningInput,
    inspection: &SigningInspection,
    options: &IosDeliveryReconcileOptions<'_>,
    debounce_map: &Mutex<BTreeMap<DebounceKey, DebounceState>>,
    gate_open: &mut G,
) -> db::Result<IosDeliveryReconcileOutcome>
where
    G: FnMut() -> GF + Send,
    GF: Future<Output = db::Result<bool>> + Send,
{
    let pipeline_id = pipeline.id.as_str();
    let target_id = ios_cfg.target_id.as_str();
    let device_alias = ios_cfg.device_alias.as_str();
    let clear_debounce = || clear_device_debounce(debounce_map, pipeline_id, device_alias);

    let target_node_hint =
        ios_delivery_node_hint_for(app_state, target_id, device_alias, &ios_cfg.node_selector);
    let hub = match hub_caller(app_state).await {
        Ok(caller) => caller,
        Err(err) => {
            record_audit_if_new(
                pipeline,
                ios_cfg,
                device_alias,
                target_node_hint.as_deref(),
                candidate,
                &idempotency_key(pipeline_id, &candidate.source_commit),
                "failed",
                "failed",
                Some(err.code()),
                Some(&err.to_string()),
                None,
            )
            .await?;
            return Ok(IosDeliveryReconcileOutcome::idle());
        }
    };

    let key = idempotency_key(pipeline_id, &candidate.source_commit);
    if let Some(existing) =
        idb::find(&hub.idempotency_scope, action::MACOS_IOS_DELIVERY, &key).await?
    {
        clear_debounce();
        if let Some(op) = db::get_operation(existing.operation_id).await?
            && op.status.is_open()
        {
            ios_delivery_wake().notify_one();
        }
        return Ok(IosDeliveryReconcileOutcome::idle());
    }

    if let Some(newer) =
        newer_or_equal_delivered_on_branch(pipeline_id, inspection, &candidate.source_commit)
            .await?
    {
        clear_debounce();
        record_audit_if_new(
            pipeline,
            ios_cfg,
            device_alias,
            target_node_hint.as_deref(),
            candidate,
            &key,
            "superseded",
            "succeeded",
            Some(ERROR_SUPERSEDED),
            Some(&format!(
                "skipping older iOS commit {} for pipeline {pipeline_id} because {newer} was already delivered",
                candidate.source_commit
            )),
            None,
        )
        .await?;
        return Ok(IosDeliveryReconcileOutcome::idle());
    }

    let delivery_node = match resolve_ios_delivery_node_for(
        app_state,
        target_id,
        device_alias,
        &ios_cfg.node_selector,
    )
    .await?
    {
        IosDeliveryNodeResolution::Resolved(node_name) => node_name,
        IosDeliveryNodeResolution::NotAvailable(msg) => {
            tracing::debug!(
                pipeline = pipeline_id,
                target_id,
                device_alias,
                reason = %msg,
                "skipping iOS delivery reconciliation while no matching managed macOS node advertises target"
            );
            return Ok(IosDeliveryReconcileOutcome::idle());
        }
        IosDeliveryNodeResolution::Ambiguous(msg) => {
            record_audit_if_new(
                pipeline,
                ios_cfg,
                device_alias,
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
            return Ok(IosDeliveryReconcileOutcome::idle());
        }
    };

    let Some(node) = db::get_node(&delivery_node).await? else {
        return Ok(IosDeliveryReconcileOutcome::idle());
    };
    if node.platform != "macos" || !node.agent {
        record_audit_if_new(
            pipeline,
            ios_cfg,
            device_alias,
            Some(delivery_node.as_str()),
            candidate,
            &key,
            "failed",
            "failed",
            Some(error_code::HOST_REFUSED),
            Some(&format!(
                "iOS delivery host {delivery_node} is not a managed macOS agent node"
            )),
            None,
        )
        .await?;
        return Ok(IosDeliveryReconcileOutcome::idle());
    }

    let mut input = match IosOperationInput::from_candidate(
        pipeline,
        ios_cfg,
        candidate,
        target_agent_sha.map(str::to_owned),
    ) {
        Ok(input) => input,
        Err(msg) => {
            record_audit_if_new(
                pipeline,
                ios_cfg,
                device_alias,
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
            return Ok(IosDeliveryReconcileOutcome::idle());
        }
    };
    input.target_node = Some(delivery_node.clone());

    // If an older operation for this pipeline is already open, wake it immediately so it
    // revalidates and yields cleanly before `deliver` rather than deferring the supersession
    // signal.
    if open_ios_delivery_operation(pipeline_id).await?.is_some() {
        ios_delivery_wake().notify_one();
        return Ok(IosDeliveryReconcileOutcome::idle());
    }

    // Apply per-pipeline post-delivery cooldown and burst debounce (with max-wait cap) unless
    // `force` is set.
    let timing = options.timing_for(ios_cfg);
    if !options.force {
        let now_utc = options.current_utc();
        let now_instant = options.current_instant();
        let cooldown_wait =
            cooldown_deadline(pipeline_id, now_utc, now_instant, timing.cooldown).await?;
        let debounce_wait = {
            let mut map = debounce_map.lock().unwrap_or_else(|e| e.into_inner());
            map.entry((pipeline_id.to_owned(), device_alias.to_owned()))
                .or_default()
                .observe(&candidate.source_commit, now_instant, timing)
        };
        let wait_until = match (cooldown_wait, debounce_wait) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        if let Some(deadline) = wait_until {
            tracing::debug!(
                pipeline = pipeline_id,
                commit = %candidate.source_commit,
                cooldown_active = cooldown_wait.is_some(),
                debounce_active = debounce_wait.is_some(),
                wait_secs = deadline.saturating_duration_since(now_instant).as_secs(),
                "deferring iOS delivery inside per-pipeline coalescing cooldown/debounce window"
            );
            return Ok(IosDeliveryReconcileOutcome::retry_after(deadline));
        }
    }

    if !gate_open().await? {
        return Ok(IosDeliveryReconcileOutcome::idle());
    }

    let input_json = serde_json::to_value(&input)
        .map_err(|err| laravel::Error::msg(format!("serialize IosOperationInput: {err}")))?;
    let fingerprint = format!("ios:{pipeline_id}:{}", candidate.source_commit);
    let admit_now = options.current_utc();

    let admitted = Box::pin(db::transaction(async |_| {
        if idb::find(&hub.idempotency_scope, action::MACOS_IOS_DELIVERY, &key)
            .await?
            .is_some()
        {
            return Ok(AdmissionOutcome::AlreadyExists);
        }
        if newer_or_equal_delivered_on_branch(pipeline_id, inspection, &candidate.source_commit)
            .await?
            .is_some()
        {
            return Ok(AdmissionOutcome::AlreadyExists);
        }
        if open_ios_delivery_operation(pipeline_id).await?.is_some() {
            return Ok(AdmissionOutcome::OtherOpen);
        }

        let op = operations::record(&delivery_node, kinds::MACOS_IOS_DELIVERY, input_json).await?;
        idb::store(
            &NewRecord {
                caller: &hub.idempotency_scope,
                scope: action::MACOS_IOS_DELIVERY,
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
            Ok(IosDeliveryReconcileOutcome::idle())
        }
        AdmissionOutcome::OtherOpen => {
            ios_delivery_wake().notify_one();
            Ok(IosDeliveryReconcileOutcome::idle())
        }
        AdmissionOutcome::Admitted(op) => {
            clear_debounce();
            let op = *op;
            let op_id = op.id;
            operations::run(app_state, op, move |state| {
                run_ios_delivery_operation_live(state, op_id, input)
            });
            Ok(IosDeliveryReconcileOutcome {
                started: vec![op_id],
                retry_after: None,
            })
        }
    }
}

enum AdmissionOutcome {
    Admitted(Box<Operation>),
    AlreadyExists,
    OtherOpen,
}

/// Resumes a running durable `macos.ios_delivery` Operation after a Hub restart.
///
/// Called from `crates/hub/src/operations.rs::resumable`. Holds no permanent lock across
/// backoff intervals; each phase dispatch claims [`delivery_lock_key`] only while active.
pub(crate) fn resume(state: &AppState, op: &Operation) -> Option<Resumed> {
    if op.node.trim().is_empty() {
        return None;
    }
    let mut input: IosOperationInput = serde_json::from_value(op.input.clone()).ok()?;
    input.validate().ok()?;
    if input.target_node.is_none() {
        input.target_node = Some(op.node.clone());
    }
    let state = state.clone();
    let op_id = op.id;
    let job: operations::Job = Box::pin(run_ios_delivery_operation_live(state, op_id, input));
    Some(Resumed::from(job))
}

/// Checks whether Hub release automation is currently enabled, unpaused, and idle (no active
/// Hub self-update or running fleet rollout).
pub(crate) async fn is_automation_open() -> db::Result<bool> {
    let row = db::sql("SELECT enabled, pause FROM hub_release_automation WHERE id = 1")?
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
        db::sql("SELECT json_extract(latest, '$.status') FROM hub_fleet_rollout WHERE id = 1")?
            .select_one()
            .await?
            .map(|row| row.try_get::<Option<String>>(0))
            .transpose()?
            .flatten();
    Ok(fleet_status.as_deref() != Some("running"))
}

fn check_name_for_pipeline(pipeline: &ReleasePipeline) -> String {
    if pipeline
        .source
        .gate_jobs
        .iter()
        .any(|job| job == DEFAULT_CHECK)
    {
        DEFAULT_CHECK.to_owned()
    } else {
        pipeline
            .source
            .gate_jobs
            .first()
            .cloned()
            .unwrap_or_else(|| DEFAULT_CHECK.to_owned())
    }
}

/// Live entry point for a `macos.ios_delivery` durable Operation (both fresh start and restart
/// recovery).
async fn run_ios_delivery_operation_live(
    app_state: AppState,
    operation_id: Uuid,
    input: IosOperationInput,
) -> JobResult {
    let service = match super::service().await {
        Ok(service) => service,
        Err(err) => {
            let err = JobError::coded(
                error_code::UNAVAILABLE,
                format!("Hub release service unavailable: {err}"),
            );
            sync_tool_on_error(&input, &err, Utc::now()).await;
            return Err(err);
        }
    };
    let record = match get_release_pipeline(&input.pipeline_id).await {
        Ok(record) => record,
        Err(err) => {
            let err = JobError::coded("ios_delivery.db_error", err.to_string());
            sync_tool_on_error(&input, &err, Utc::now()).await;
            return Err(err);
        }
    };
    let Some(record) = record else {
        let err = fail_and_audit(
            operation_id,
            &input,
            error_code::POLICY_VIOLATION,
            format!(
                "release pipeline {:?} no longer exists; refusing iOS delivery",
                input.pipeline_id
            ),
        )
        .await;
        sync_tool_on_error(&input, &err, Utc::now()).await;
        return Err(err);
    };
    let pipeline = record.pipeline;
    let Some(ios_cfg) = pipeline.ios_delivery.as_ref() else {
        let err = fail_and_audit(
            operation_id,
            &input,
            error_code::POLICY_VIOLATION,
            format!(
                "release pipeline {:?} is not an ios_device pipeline",
                input.pipeline_id
            ),
        )
        .await;
        sync_tool_on_error(&input, &err, Utc::now()).await;
        return Err(err);
    };
    let device_matches = if let Some(pkg) = input.package.as_deref() {
        input.device_node.as_deref() == Some(input.device_alias.as_str())
            && (pipeline.effective_package() == pkg
                || pipeline.id.as_str() == pkg
                || ios_cfg.target_id.as_str() == pkg)
    } else {
        ios_cfg.device_alias == input.device_alias
    };
    if pipeline.kind != PipelineKind::IosDevice
        || ios_cfg.target_id != input.target_id
        || !device_matches
        || !pipeline
            .source
            .repository
            .eq_ignore_ascii_case(&input.repository)
    {
        let err = fail_and_audit(
            operation_id,
            &input,
            error_code::POLICY_VIOLATION,
            format!(
                "release pipeline {:?} configuration changed since admission; refusing stale iOS delivery",
                input.pipeline_id
            ),
        )
        .await;
        sync_tool_on_error(&input, &err, Utc::now()).await;
        return Err(err);
    }

    let check_name = check_name_for_pipeline(&pipeline);
    let source = match ReleaseSettings::new(&pipeline.source.repository, check_name) {
        Ok(source) => source,
        Err(err) => {
            let err = JobError::coded(
                error_code::POLICY_VIOLATION,
                format!(
                    "invalid repository settings for pipeline {}: {err}",
                    pipeline.id
                ),
            );
            sync_tool_on_error(&input, &err, Utc::now()).await;
            return Err(err);
        }
    };
    let contract = CiPipelineContract::from_release_pipeline(&pipeline);
    let max_inner_bytes = contract.max_inner_payload_bytes;

    let settings = service.settings.clone();
    let db_path = service.settings.database_path().to_path_buf();
    let pipeline_id_for_gate = input.pipeline_id.clone();
    let source_for_reval = source.clone();
    let contract_for_reval = contract.clone();
    let api_for_reval = app_state.github_api.clone();
    let source_for_download = source;
    let contract_for_download = contract;
    let api_for_download = app_state.github_api.clone();

    Box::pin(run_ios_delivery_operation_with_limits(
        app_state,
        operation_id,
        input,
        max_inner_bytes,
        IosDeliveryBackoff::default(),
        ios_delivery_wake(),
        move || {
            let settings = settings.clone();
            let pipeline_id = pipeline_id_for_gate.clone();
            async move {
                if settings.current().is_err() || !is_automation_open().await? {
                    return Ok(false);
                }
                let enabled = get_release_pipeline(&pipeline_id)
                    .await
                    .map_err(|err| laravel::Error::msg(err.to_string()))?
                    .is_some_and(|rec| rec.pipeline.enabled);
                Ok(enabled)
            }
        },
        move |commit, run_id, run_attempt, artifact_id| {
            let source = source_for_reval.clone();
            let contract = contract_for_reval.clone();
            let api = api_for_reval.clone();
            async move {
                tokio::time::timeout(
                    CHECK_TIMEOUT,
                    source.revalidate_pipeline(
                        &api,
                        &contract,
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
            let contract = contract_for_download.clone();
            let api = api_for_download.clone();
            let db_path = db_path.clone();
            let candidate = candidate.clone();
            async move {
                let staging_root = macos_auto::staging_storage_root(&db_path).map_err(|err| {
                    ArtifactDownloadError::Unavailable(format!(
                        "iOS delivery staging root unavailable: {err}"
                    ))
                })?;
                let staging_root_for_mkdir = staging_root.clone();
                tokio::task::spawn_blocking(move || {
                    macos_auto::ensure_protected_private_dir(&staging_root_for_mkdir)
                })
                .await
                .map_err(|err| {
                    ArtifactDownloadError::Unavailable(format!(
                        "iOS delivery staging directory worker failed: {err}"
                    ))
                })?
                .map_err(|err| {
                    ArtifactDownloadError::Unavailable(format!(
                        "iOS delivery staging directory unavailable: {err}"
                    ))
                })?;
                source
                    .download_signing_artifact_zip_for_contract(
                        &api,
                        &contract,
                        &candidate,
                        &staging_root,
                    )
                    .await
            }
        },
    ))
    .await
}

/// Core durable two-phase iOS delivery state machine (`prepare` -> `deliver`).
///
/// Injectable `gate_open`, `revalidate`, `download_artifact`, and `backoff` allow deterministic
/// offline testing of gating, supersession, CI-artifact download/staging/cleanup, transient retry
/// with fresh numbered steps, uncertain replay with stable order IDs, restart recovery, and
/// permanent failure refusal.
#[cfg(test)]
pub(crate) async fn run_ios_delivery_operation<G, GF, R, RF, D, DF>(
    app_state: AppState,
    operation_id: Uuid,
    input: IosOperationInput,
    backoff: IosDeliveryBackoff,
    gate_open: G,
    revalidate: R,
    download_artifact: D,
) -> JobResult
where
    G: FnMut() -> GF + Send,
    GF: Future<Output = db::Result<bool>> + Send,
    R: FnMut(String, u64, u32, u64) -> RF + Send,
    RF: Future<Output = crate::github::Result<PipelineRevalidation>> + Send,
    D: FnMut(&VerifiedCiSigningInput) -> DF + Send,
    DF: Future<Output = Result<DownloadedArtifactZip, ArtifactDownloadError>> + Send,
{
    Box::pin(run_ios_delivery_operation_with_limits(
        app_state,
        operation_id,
        input,
        MAX_UNSIGNED_ARCHIVE_BYTES,
        backoff,
        ios_delivery_wake(),
        gate_open,
        revalidate,
        download_artifact,
    ))
    .await
}

async fn resolve_operation_delivery_node(
    app_state: &AppState,
    operation_id: Uuid,
    input: &mut IosOperationInput,
) -> Result<String, JobError> {
    if let Some(node) = input.target_node.clone()
        && !node.trim().is_empty()
    {
        return Ok(node);
    }
    match db::get_operation(operation_id).await {
        Ok(Some(op)) if !op.node.trim().is_empty() => {
            // Preserve the already-recorded target node (e.g., operations recorded before the
            // delivery Mac went offline or restarted before reporting NodeState) so the normal
            // readiness wait loop handles reconnects cleanly.
            input.target_node = Some(op.node.clone());
            Ok(op.node)
        }
        Ok(_) => {
            let selector = get_release_pipeline(&input.pipeline_id)
                .await
                .ok()
                .flatten()
                .and_then(|rec| rec.pipeline.ios_delivery)
                .map(|cfg| cfg.node_selector)
                .unwrap_or_default();
            match resolve_ios_delivery_node_for(
                app_state,
                input.target_id.as_str(),
                &input.device_alias,
                &selector,
            )
            .await
            {
                Ok(IosDeliveryNodeResolution::Resolved(node)) => {
                    input.target_node = Some(node.clone());
                    Ok(node)
                }
                Ok(
                    IosDeliveryNodeResolution::NotAvailable(msg)
                    | IosDeliveryNodeResolution::Ambiguous(msg),
                ) => Err(fail_and_audit(operation_id, input, error_code::HOST_REFUSED, msg).await),
                Err(err) => Err(JobError::coded("ios_delivery.db_error", err.to_string())),
            }
        }
        Err(err) => Err(JobError::coded("ios_delivery.db_error", err.to_string())),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "injectable wake, gate, revalidation, and artifact download closures for deterministic tests"
)]
async fn run_ios_delivery_operation_with_limits<G, GF, R, RF, D, DF>(
    app_state: AppState,
    operation_id: Uuid,
    input: IosOperationInput,
    max_inner_bytes: u64,
    backoff: IosDeliveryBackoff,
    wake: &Notify,
    gate_open: G,
    revalidate: R,
    download_artifact: D,
) -> JobResult
where
    G: FnMut() -> GF + Send,
    GF: Future<Output = db::Result<bool>> + Send,
    R: FnMut(String, u64, u32, u64) -> RF + Send,
    RF: Future<Output = crate::github::Result<PipelineRevalidation>> + Send,
    D: FnMut(&VerifiedCiSigningInput) -> DF + Send,
    DF: Future<Output = Result<DownloadedArtifactZip, ArtifactDownloadError>> + Send,
{
    let input_for_sync = input.clone();
    match Box::pin(run_ios_delivery_operation_inner(
        app_state,
        operation_id,
        input,
        max_inner_bytes,
        backoff,
        wake,
        gate_open,
        revalidate,
        download_artifact,
    ))
    .await
    {
        Ok(value) => {
            sync_tool_installed(&input_for_sync, Utc::now()).await;
            Ok(value)
        }
        Err(err) => {
            sync_tool_on_error(&input_for_sync, &err, Utc::now()).await;
            Err(err)
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "injectable wake, gate, revalidation, and artifact download closures for deterministic tests"
)]
async fn run_ios_delivery_operation_inner<G, GF, R, RF, D, DF>(
    app_state: AppState,
    operation_id: Uuid,
    mut input: IosOperationInput,
    max_inner_bytes: u64,
    backoff: IosDeliveryBackoff,
    wake: &Notify,
    mut gate_open: G,
    mut revalidate: R,
    mut download_artifact: D,
) -> JobResult
where
    G: FnMut() -> GF + Send,
    GF: Future<Output = db::Result<bool>> + Send,
    R: FnMut(String, u64, u32, u64) -> RF + Send,
    RF: Future<Output = crate::github::Result<PipelineRevalidation>> + Send,
    D: FnMut(&VerifiedCiSigningInput) -> DF + Send,
    DF: Future<Output = Result<DownloadedArtifactZip, ArtifactDownloadError>> + Send,
{
    if let Err(msg) = input.validate() {
        return Err(JobError::coded(error_code::VALIDATION_FAILED, msg));
    }

    let delivery_node = Box::pin(resolve_operation_delivery_node(
        &app_state,
        operation_id,
        &mut input,
    ))
    .await?;

    // If `deliver` already completed before a crash right before `finish_operation`, replay it.
    if let Some(done) = operations::load_step(STEP_DELIVERED)
        .await
        .map_err(|err| JobError::coded("ios_delivery.db_error", err))?
    {
        return Ok(done);
    }

    let mut presence_rx = app_state.presence.changes();
    let mut ctx = PhaseContext {
        app_state: &app_state,
        operation_id,
        target_node: &delivery_node,
        input: &input,
        max_inner_bytes: max_inner_bytes.clamp(1, MAX_UNSIGNED_ARCHIVE_BYTES),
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
        .map_err(|err| JobError::coded("ios_delivery.db_error", err))?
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
    // and delivery host readiness before every dispatch).
    let delivered = Box::pin(run_deliver_phase(&mut ctx, &prepared)).await?;

    let result_value = serde_json::to_value(&delivered).map_err(|err| {
        JobError::coded(
            ERROR_BAD_RECEIPT,
            format!("encode iOS delivery result: {err}"),
        )
    })?;
    operations::record_step(STEP_DELIVERED, &result_value)
        .await
        .map_err(|err| JobError::coded("ios_delivery.db_error", err))?;

    if let Err(err) = record_delivery_success(operation_id, &input, &delivered).await {
        tracing::warn!(%err, id = %operation_id, "record iOS delivery success activity");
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

enum HostAcquire {
    Ready(orbit_hub_core::locks::Claim),
    Retry { watch_locks: LockWatch },
}

struct PhaseContext<'a, G, R, D> {
    app_state: &'a AppState,
    operation_id: Uuid,
    target_node: &'a str,
    input: &'a IosOperationInput,
    max_inner_bytes: u64,
    backoff: IosDeliveryBackoff,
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

struct StagingCleanupGuard {
    state: AppState,
    node: String,
    carrier: Carrier,
    object: Option<ObjectKey>,
}

impl StagingCleanupGuard {
    /// Deletes the staged object now. A caller that is dropped meanwhile still leaves it to `Drop`.
    async fn clean_up(&mut self) {
        if let Some(object) = &self.object {
            delete_staged_object_bounded(&self.state, self.carrier, &self.node, object.as_str())
                .await;
        }
        self.object = None;
    }
}

impl Drop for StagingCleanupGuard {
    fn drop(&mut self) {
        let Some(object) = self.object.take() else {
            return;
        };
        let state = self.state.clone();
        let node = self.node.clone();
        let carrier = self.carrier;
        if tokio::runtime::Handle::try_current().is_ok() {
            // With the job's context, which a job that is dropped still has here: the deletion reads the node's record.
            laravel::task::spawn(async move {
                delete_staged_object_bounded(&state, carrier, &node, object.as_str()).await;
            });
        }
    }
}

async fn delete_staged_object_bounded(state: &AppState, carrier: Carrier, node: &str, name: &str) {
    if tokio::time::timeout(
        OBJECT_CLEANUP_TIMEOUT,
        objects::discard(state, carrier, Place::In(node), name),
    )
    .await
    .is_err()
    {
        tracing::warn!(
            object = name,
            timeout_secs = OBJECT_CLEANUP_TIMEOUT.as_secs(),
            "timed out deleting staged iOS input object; it will expire in a day"
        );
    }
}

fn ios_input_object_key(
    source_commit: &str,
    sha256: &Sha256Hex,
    attempt: u32,
) -> Result<ObjectKey, String> {
    let key = format!(
        "ios-in-{}-{}-a{attempt}",
        &source_commit[..12],
        &sha256.as_str()[..16]
    );
    ObjectKey::parse(&key).ok_or_else(|| format!("invalid iOS staging object key {key:?}"))
}

fn extract_ios_unsigned_zip(
    outer_zip_path: &Path,
    max_inner_bytes: u64,
) -> Result<ExtractedIosUnsignedZip, String> {
    let bound_limit = max_inner_bytes.clamp(1, MAX_UNSIGNED_ARCHIVE_BYTES);
    let file = File::open(outer_zip_path)
        .map_err(|err| format!("open downloaded outer iOS artifact ZIP: {err}"))?;
    let mut archive = zip::ZipArchive::new(file)
        .map_err(|err| format!("outer GitHub iOS artifact is not a valid ZIP: {err}"))?;
    let entry_count = archive.len();
    if !(1..=2).contains(&entry_count) {
        return Err(format!(
            "verified outer iOS artifact ZIP must contain 1..=2 entries, got {entry_count}"
        ));
    }

    let mut seen = HashSet::with_capacity(entry_count);
    let mut archive_entry: Option<(String, Vec<u8>)> = None;
    let mut sidecar_entry: Option<(String, Vec<u8>)> = None;

    for index in 0..entry_count {
        let entry = archive
            .by_index(index)
            .map_err(|err| format!("read outer iOS artifact ZIP entry {index}: {err}"))?;
        let name = entry
            .name()
            .map_err(|err| format!("invalid outer iOS artifact ZIP entry name at {index}: {err}"))?
            .into_owned();
        if name.is_empty()
            || name.starts_with('.')
            || name.contains('/')
            || name.contains('\\')
            || name.contains('\0')
            || name == "."
            || name == ".."
            || name.len() > 255
            || entry.is_dir()
        {
            return Err(format!("unsafe outer iOS artifact ZIP entry name {name:?}"));
        }
        if !seen.insert(name.clone()) {
            return Err(format!(
                "duplicate entry {name:?} in outer iOS artifact ZIP"
            ));
        }
        if entry.is_symlink() {
            return Err(format!(
                "refusing symlink entry {name:?} in outer iOS artifact ZIP"
            ));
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

        let (is_archive, limit) = if name.ends_with(".zip") && name != ".zip" {
            (true, bound_limit)
        } else if name.ends_with(".sha256") && name != ".sha256" {
            (false, macos_auto::MAX_SHA256_SIDECAR_BYTES)
        } else {
            return Err(format!(
                "expected inner .zip archive (and optional matching .sha256 sidecar) in verified iOS artifact, got {name:?}"
            ));
        };

        let declared_size = entry.size();
        if declared_size == 0 || declared_size > limit {
            return Err(format!(
                "outer iOS artifact ZIP entry {name:?} size {declared_size} must be within 1..={limit}"
            ));
        }
        let mut bytes = Vec::with_capacity(declared_size.min(64 * 1024 * 1024) as usize);
        entry
            .take(limit + 1)
            .read_to_end(&mut bytes)
            .map_err(|err| format!("extract outer iOS artifact entry {name:?}: {err}"))?;
        let actual_bytes = bytes.len() as u64;
        if actual_bytes == 0 || actual_bytes > limit {
            return Err(format!(
                "extracted outer iOS artifact entry {name:?} size {actual_bytes} out of bounds"
            ));
        }
        if actual_bytes != declared_size {
            return Err(format!(
                "extracted outer iOS artifact entry {name:?} size {actual_bytes} disagreed with ZIP header {declared_size}"
            ));
        }

        if is_archive {
            if archive_entry.replace((name, bytes)).is_some() {
                return Err(
                    "verified outer iOS artifact ZIP must contain exactly one .zip archive"
                        .to_owned(),
                );
            }
        } else if sidecar_entry.replace((name, bytes)).is_some() {
            return Err(
                "verified outer iOS artifact ZIP must contain at most one .sha256 sidecar"
                    .to_owned(),
            );
        }
    }

    let Some((archive_name, payload)) = archive_entry else {
        return Err("verified outer iOS artifact ZIP is missing inner .zip archive".to_owned());
    };
    let actual_bytes = payload.len() as u64;
    if !payload.starts_with(&ZIP_LOCAL_HEADER_MAGIC) {
        return Err(format!(
            "extracted inner iOS unsigned ZIP {archive_name:?} is missing PK local ZIP header"
        ));
    }
    let sha_hex = HEXLOWER.encode(&Sha256::digest(&payload));
    let sha256 = Sha256Hex::parse(&sha_hex)
        .ok_or_else(|| "computed inner iOS unsigned ZIP SHA-256 invalid".to_owned())?;
    macos_auto::verify_optional_sha256_sidecar(
        &archive_name,
        &sha256,
        sidecar_entry
            .as_ref()
            .map(|(name, bytes)| (name.as_str(), bytes.as_slice())),
    )
    .map_err(macos_auto::Sha256SidecarError::into_message)?;
    verify_ios_unsigned_inner_zip(&payload)?;

    Ok(ExtractedIosUnsignedZip {
        bytes: actual_bytes,
        sha256,
        payload,
    })
}

/// Validates the inner unsigned iOS `.app` ZIP on the Hub before staging it to the delivery
/// host's JetStream object store.
///
/// Enforces bounded entry count and uncompressed byte total, strict path containment, single
/// top-level `<App>.app/` root with `<App>.app/Info.plist`, refusal of symlinks, non-regular
/// modes, `_CodeSignature` metadata, embedded provisioning profiles, AppleDouble entries, and
/// APFS exact + implicit ancestor-directory case collisions.
fn verify_ios_unsigned_inner_zip(zip_bytes: &[u8]) -> Result<(), String> {
    let mut inner = zip::ZipArchive::new(std::io::Cursor::new(zip_bytes))
        .map_err(|err| format!("inner unsigned iOS archive is not a valid ZIP: {err}"))?;
    if inner.is_empty() || inner.len() > MAX_ARCHIVE_ENTRIES {
        return Err(format!(
            "inner unsigned iOS ZIP entry count {} must be within 1..={MAX_ARCHIVE_ENTRIES}",
            inner.len()
        ));
    }

    let mut seen_folded = HashSet::with_capacity(inner.len());
    let mut seen_dirs: HashMap<String, String> = HashMap::new();
    let mut app_root: Option<String> = None;
    let mut has_info_plist = false;
    let mut total_uncompressed: u64 = 0;

    for index in 0..inner.len() {
        let entry = inner
            .by_index(index)
            .map_err(|err| format!("read inner iOS ZIP entry {index}: {err}"))?;
        let name = entry
            .name()
            .map_err(|err| format!("invalid inner iOS ZIP entry name at {index}: {err}"))?
            .into_owned();
        let trimmed = name.trim_end_matches('/');
        if name.is_empty()
            || trimmed.is_empty()
            || name.starts_with('/')
            || name.contains('\\')
            || name.as_bytes().contains(&0)
        {
            return Err(format!("unsafe path {name:?} in unsigned iOS .app ZIP"));
        }
        let segments: Vec<&str> = trimmed.split('/').collect();
        if segments
            .iter()
            .any(|seg| seg.is_empty() || *seg == "." || *seg == "..")
        {
            return Err(format!(
                "unsafe path segment in {name:?} inside unsigned iOS .app ZIP"
            ));
        }
        if segments
            .iter()
            .any(|seg| seg.starts_with("._") || *seg == "__MACOSX" || *seg == ".DS_Store")
        {
            return Err(format!(
                "metadata or AppleDouble entry {name:?} refused in unsigned iOS .app ZIP"
            ));
        }

        let root = segments[0];
        if !root.ends_with(".app") || root == ".app" {
            return Err(format!(
                "entry {name:?} must reside under a single top-level <App>.app/ root"
            ));
        }
        match app_root.as_deref() {
            Some(existing) if existing != root => {
                return Err(format!(
                    "unsigned iOS .app ZIP must contain a single .app root (found {existing:?} and {root:?})"
                ));
            }
            None => app_root = Some(root.to_owned()),
            Some(_) => {}
        }

        if entry.is_symlink() {
            return Err(format!(
                "symlink entry {name:?} refused in unsigned iOS .app ZIP"
            ));
        }
        if let Some(mode) = entry.unix_mode() {
            let kind = mode & 0o170_000;
            if kind == 0o120_000 {
                return Err(format!(
                    "symlink entry {name:?} refused in unsigned iOS .app ZIP"
                ));
            }
            if kind != 0 && kind != 0o100_000 && kind != 0o040_000 {
                return Err(format!(
                    "non-regular entry {name:?} (mode {mode:#o}) refused in unsigned iOS .app ZIP"
                ));
            }
        }
        if segments
            .iter()
            .any(|seg| seg.eq_ignore_ascii_case("_CodeSignature"))
        {
            return Err(format!(
                "unsigned iOS .app ZIP unexpectedly contains code signature metadata {name:?}"
            ));
        }
        if let Some(leaf) = segments.last() {
            let leaf_lower = leaf.to_ascii_lowercase();
            if leaf_lower.ends_with(".mobileprovision") || leaf_lower.ends_with(".provisionprofile")
            {
                return Err(format!(
                    "provisioning profile {name:?} refused in unsigned iOS .app ZIP"
                ));
            }
        }

        let folded = trimmed.to_ascii_lowercase();
        if !seen_folded.insert(folded) {
            return Err(format!(
                "duplicate or case-colliding entry {name:?} in unsigned iOS .app ZIP"
            ));
        }
        // Track canonical casing of every ancestor directory (and directory entry itself) so
        // implicit APFS case collisions like `Acme.app/PlugIns/Ext.appex/Info.plist` +
        // `Acme.app/plugins/Ext.appex/Ext` fail closed even without explicit directory entries.
        let dir_depth = if entry.is_dir() {
            segments.len()
        } else {
            segments.len().saturating_sub(1)
        };
        let mut prefix = String::new();
        for seg in segments.iter().take(dir_depth) {
            if !prefix.is_empty() {
                prefix.push('/');
            }
            prefix.push_str(seg);
            let folded_dir = prefix.to_ascii_lowercase();
            match seen_dirs.get(&folded_dir) {
                Some(existing) if existing != &prefix => {
                    return Err(format!(
                        "APFS case-colliding directory {prefix:?} conflicts with {existing:?} in unsigned iOS .app ZIP"
                    ));
                }
                None => {
                    seen_dirs.insert(folded_dir, prefix.clone());
                }
                Some(_) => {}
            }
        }

        total_uncompressed = total_uncompressed
            .checked_add(entry.size())
            .ok_or_else(|| "unsigned iOS .app ZIP total uncompressed size overflow".to_owned())?;
        if total_uncompressed > MAX_IOS_INNER_UNCOMPRESSED_BYTES {
            return Err(format!(
                "unsigned iOS .app ZIP uncompressed size {total_uncompressed} exceeds cap {MAX_IOS_INNER_UNCOMPRESSED_BYTES}"
            ));
        }

        if !entry.is_dir() && segments.len() == 2 && segments[1] == "Info.plist" {
            has_info_plist = true;
        }
    }

    if app_root.is_none() || !has_info_plist {
        return Err("unsigned iOS .app ZIP is missing top-level <App>.app/Info.plist".into());
    }
    Ok(())
}

/// What carries this Operation's unsigned archive: what an earlier run or attempt recorded, or what the
/// delivery Mac is ready for now, which this records. Call it with the Mac's lock held and before anything
/// is staged.
///
/// # Errors
/// As [`check_carrier`], or the step cannot be read or recorded.
async fn delivery_carrier(
    app_state: &AppState,
    operation_id: Uuid,
    node: &str,
    input: &IosOperationInput,
) -> Result<Carrier, JobError> {
    let failed = |err: String| JobError::coded("ios_delivery.db_error", err);
    let recorded = operations::load_step(STEP_CARRIER).await.map_err(failed)?;
    if let Some(recorded) = recorded {
        let carrier = serde_json::from_value(recorded).map_err(|err| {
            JobError::coded(
                error_code::EVIDENCE_INVALID,
                format!("corrupt stored carrier step: {err}"),
            )
        })?;
        return check_carrier(app_state, operation_id, node, input, Some(carrier)).await;
    }
    // Without the step, an order that went out named no carrier. Its replay has the same id and must be the same order.
    let sent = db::order_transports::may_have_reached(operation_id, node)
        .await
        .map_err(|err| failed(operations::db_err(err)))?;
    let chosen = sent.then_some(Carrier::Nats);
    let carrier = check_carrier(app_state, operation_id, node, input, chosen).await?;
    operations::record_step(STEP_CARRIER, &json!(carrier))
        .await
        .map_err(failed)?;
    Ok(carrier)
}

/// Whether `chosen` can still bring the archive to `node`, or without one what can: the bulk lane when
/// [`bulk::hub_carrier`] permits it and the Mac's agent said that it reads the carrier of an iOS input, else the
/// broker while it reaches the Mac. A pinned Hub key alone says nothing about the agent's iOS orders.
///
/// # Errors
/// [`bulk::PIN_MISMATCH`], [`bulk::NO_ENDPOINT`] or [`ERROR_CARRIER_UNAVAILABLE`], audited. No other carrier takes
/// the place of `chosen`.
async fn check_carrier(
    app_state: &AppState,
    operation_id: Uuid,
    node: &str,
    input: &IosOperationInput,
    chosen: Option<Carrier>,
) -> Result<Carrier, JobError> {
    let known = app_state.node_states.known_roles(node);
    let ready =
        if chosen != Some(Carrier::Nats) && known.supports(IOS_DELIVERY_BULK_INPUT_CAPABILITY) {
            bulk::hub_carrier(app_state, node).await
        } else {
            // Nothing goes to a Mac that pinned another Hub's key, over the broker neither.
            bulk::carrier(app_state, &[node])
                .await
                .map(|_| Carrier::Nats)
        };
    let refusal = match ready {
        Ok(ready) => {
            let presence = &app_state.presence;
            let bus_only =
                presence.transport(node) == Some(Transport::Bus) && !presence.on_nats(node);
            let carrier = chosen.unwrap_or(ready);
            if carrier == ready && !(carrier == Carrier::Nats && bus_only) {
                return Ok(carrier);
            }
            let why = match carrier {
                Carrier::Bulk => {
                    "no longer takes an iOS archive over the bulk lane, which this delivery uses"
                }
                Carrier::Nats => {
                    "is on the message bus alone and takes no iOS archive over the bulk lane for this delivery"
                }
            };
            JobError::coded(
                ERROR_CARRIER_UNAVAILABLE,
                format!("iOS delivery host {node} {why}"),
            )
        }
        Err(err) if matches!(err.code(), bulk::PIN_MISMATCH | bulk::NO_ENDPOINT) => err,
        Err(err) => return Err(JobError::coded("ios_delivery.db_error", err)),
    };
    let message = refusal.message().to_owned();
    Err(fail_and_audit(operation_id, input, refusal.code(), message).await)
}

async fn run_prepare_phase<G, GF, R, RF, D, DF>(
    ctx: &mut PhaseContext<'_, G, R, D>,
) -> Result<PreparedStepRecord, JobError>
where
    G: FnMut() -> GF + Send,
    GF: Future<Output = db::Result<bool>> + Send,
    R: FnMut(String, u64, u32, u64) -> RF + Send,
    RF: Future<Output = crate::github::Result<PipelineRevalidation>> + Send,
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
                    "iOS delivery prepare exceeded maximum transient attempts ({})",
                    ctx.backoff.max_transient_attempts
                ),
            )
            .await);
        }

        let Some(candidate) = check_gate_and_eligibility(ctx, &mut wait_index).await? else {
            continue;
        };

        let claim = match acquire_host_for_dispatch(
            ctx.app_state,
            ctx.operation_id,
            ctx.target_node,
            ctx.input,
        )
        .await?
        {
            HostAcquire::Ready(claim) => claim,
            HostAcquire::Retry { watch_locks } => {
                let delay = ctx.backoff.delay_for(wait_index);
                wait_index = wait_index.saturating_add(1);
                wait_for_retry_or_return(ctx, delay, watch_locks, WakePolicy::Backoff).await?;
                continue;
            }
        };

        let carrier =
            delivery_carrier(ctx.app_state, ctx.operation_id, ctx.target_node, ctx.input).await?;

        let downloaded = match (ctx.download_artifact)(&candidate).await {
            Ok(downloaded) => downloaded,
            Err(ArtifactDownloadError::Unavailable(msg)) => {
                drop(claim);
                let delay = ctx.backoff.delay_for(wait_index);
                wait_index = wait_index.saturating_add(1);
                tracing::warn!(
                    id = %ctx.operation_id,
                    pipeline = %ctx.input.pipeline_id,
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
        let max_inner_bytes = ctx.max_inner_bytes;
        let extracted_res = tokio::task::spawn_blocking(move || {
            extract_ios_unsigned_zip(&outer_path, max_inner_bytes)
        })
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
            match ios_input_object_key(&ctx.input.source_commit, &extracted.sha256, attempt) {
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

        let mut staging_guard = StagingCleanupGuard {
            state: ctx.app_state.clone(),
            node: ctx.target_node.to_owned(),
            carrier,
            object: Some(object_key.clone()),
        };

        let mut cursor = std::io::Cursor::new(extracted.payload);
        let put_result = tokio::time::timeout(
            TRANSFER_TIMEOUT,
            objects::stage_for_node(
                ctx.app_state,
                carrier,
                ctx.target_node,
                object_key.as_str(),
                Kind::IosDelivery,
                &mut cursor,
                ctx.max_inner_bytes,
            ),
        )
        .await;
        let written = match put_result {
            Ok(Ok(written)) => written,
            Ok(Err(msg)) => {
                staging_guard.clean_up().await;
                drop(claim);
                let delay = ctx.backoff.delay_for(wait_index);
                wait_index = wait_index.saturating_add(1);
                tracing::warn!(
                    id = %ctx.operation_id,
                    pipeline = %ctx.input.pipeline_id,
                    commit = %ctx.input.source_commit,
                    delay_secs = delay.as_secs(),
                    message = %msg,
                    "transient failure staging CI iOS unsigned ZIP for the delivery host; backing off"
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
                staging_guard.clean_up().await;
                drop(claim);
                let msg = format!(
                    "timed out staging CI iOS unsigned ZIP for {} after {}s",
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
            staging_guard.clean_up().await;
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

        let order = IosDeliveryOrder::Prepare {
            target_id: ctx.input.target_id.clone(),
            device_alias: ctx.input.device_alias.clone(),
            release_id: ctx.input.release_id.clone(),
            repository: ctx.input.repository.clone(),
            source_commit: ctx.input.source_commit.clone(),
            ci_run_id: ctx.input.ci_run_id,
            ci_run_attempt: ctx.input.ci_run_attempt,
            ci_artifact_id: ctx.input.ci_artifact_id,
            input: IosObjectInput {
                object_key: object_key.clone(),
                sha256: extracted.sha256,
                bytes: extracted.bytes,
                carrier,
            },
        };
        if let Err(msg) = order.validate() {
            staging_guard.clean_up().await;
            drop(claim);
            return Err(fail_and_audit(
                ctx.operation_id,
                ctx.input,
                error_code::VALIDATION_FAILED,
                msg,
            )
            .await);
        }

        // The download and the staging took a while: the Mac must still take what the order names.
        if let Err(err) = check_carrier(
            ctx.app_state,
            ctx.operation_id,
            ctx.target_node,
            ctx.input,
            Some(carrier),
        )
        .await
        {
            staging_guard.clean_up().await;
            return Err(err);
        }

        let step_name = format!("prepare-{attempt}");
        let reply = send_delivery_step(ctx.app_state, ctx.target_node, &step_name, &order).await;
        // Always delete the staged input object and release the delivery lock before any backoff,
        // audit, or next phase check.
        staging_guard.clean_up().await;
        drop(claim);

        match reply {
            Ok(action_result) if action_result.ok => {
                let receipt: IosDeliveryReceipt = serde_json::from_value(action_result.output)
                    .map_err(|err| {
                        JobError::coded(
                            ERROR_BAD_RECEIPT,
                            format!("malformed iOS delivery prepare receipt: {err}"),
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
                let IosDeliveryReceipt::Prepared {
                    target_id,
                    device_alias,
                    release_id,
                    source_commit,
                    marketing_version,
                    build_number,
                    unsigned_sha256,
                    evidence_sha256,
                    app_launched,
                    unsigned_bytes,
                    ..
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
                if app_launched {
                    return Err(fail_and_audit(
                        ctx.operation_id,
                        ctx.input,
                        ERROR_BAD_RECEIPT,
                        "prepared receipt must confirm app_launched is false".into(),
                    )
                    .await);
                }

                let record = PreparedStepRecord {
                    target_id,
                    device_alias,
                    release_id,
                    source_commit,
                    marketing_version,
                    build_number,
                    unsigned_sha256,
                    evidence_sha256,
                    unsigned_bytes: unsigned_bytes.unwrap_or(extracted.bytes),
                    attempt,
                };
                let value = serde_json::to_value(&record).map_err(|err| {
                    JobError::coded(ERROR_BAD_RECEIPT, format!("encode prepared step: {err}"))
                })?;
                operations::record_step(STEP_PREPARED, &value)
                    .await
                    .map_err(|err| JobError::coded("ios_delivery.db_error", err))?;

                tracing::info!(
                    id = %ctx.operation_id,
                    pipeline = %ctx.input.pipeline_id,
                    target_id = %record.target_id,
                    device_alias = %record.device_alias,
                    node = %ctx.target_node,
                    commit = %ctx.input.source_commit,
                    build = %record.build_number,
                    version = %record.marketing_version,
                    attempt,
                    ?carrier,
                    "completed iOS delivery prepare phase"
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
                    .unwrap_or("iOS delivery prepare phase failed");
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
                        pipeline = %ctx.input.pipeline_id,
                        commit = %ctx.input.source_commit,
                        attempt,
                        error_code = code,
                        delay_secs = delay.as_secs(),
                        "iOS delivery prepare settled with retryable error; advancing step after backoff"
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
                // the exact same stable order ID against the delivery host's journal.
                uncertain_replays = uncertain_replays.saturating_add(1);
                if uncertain_replays > ctx.backoff.max_uncertain_replays {
                    return Err(fail_and_audit(
                        ctx.operation_id,
                        ctx.input,
                        err.code(),
                        format!(
                            "iOS delivery prepare uncertain replay limit ({}) exceeded: {}",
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
                    pipeline = %ctx.input.pipeline_id,
                    commit = %ctx.input.source_commit,
                    attempt,
                    replay = uncertain_replays,
                    error_code = err.code(),
                    delay_secs = delay.as_secs(),
                    "iOS delivery prepare outcome uncertain; replaying same stable order ID after backoff"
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
    RF: Future<Output = crate::github::Result<PipelineRevalidation>> + Send,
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
                    "iOS delivery deliver exceeded maximum transient attempts ({})",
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

        let claim = match acquire_host_for_dispatch(
            ctx.app_state,
            ctx.operation_id,
            ctx.target_node,
            ctx.input,
        )
        .await?
        {
            HostAcquire::Ready(claim) => claim,
            HostAcquire::Retry { watch_locks } => {
                let delay = ctx.backoff.delay_for(wait_index);
                wait_index = wait_index.saturating_add(1);
                wait_for_retry_or_return(ctx, delay, watch_locks, WakePolicy::Backoff).await?;
                continue;
            }
        };

        let order = IosDeliveryOrder::Deliver {
            target_id: ctx.input.target_id.clone(),
            device_alias: ctx.input.device_alias.clone(),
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
        let reply = send_delivery_step(ctx.app_state, ctx.target_node, &step_name, &order).await;
        // Release the delivery locks immediately before any backoff or settlement.
        drop(claim);

        match reply {
            Ok(action_result) if action_result.ok => {
                let receipt: IosDeliveryReceipt = serde_json::from_value(action_result.output)
                    .map_err(|err| {
                        JobError::coded(
                            ERROR_BAD_RECEIPT,
                            format!("malformed iOS delivery deliver receipt: {err}"),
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
                let IosDeliveryReceipt::Delivered {
                    target_id,
                    device_alias,
                    release_id,
                    source_commit,
                    marketing_version,
                    build_number,
                    unsigned_sha256,
                    evidence_sha256,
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
                if target_id != prepared.target_id
                    || device_alias != prepared.device_alias
                    || marketing_version != prepared.marketing_version
                    || build_number != prepared.build_number
                    || unsigned_sha256 != prepared.unsigned_sha256
                    || evidence_sha256 != prepared.evidence_sha256
                    || app_launched
                {
                    return Err(fail_and_audit(
                        ctx.operation_id,
                        ctx.input,
                        ERROR_BAD_RECEIPT,
                        "deliver receipt metadata disagreed with prepared iOS release".into(),
                    )
                    .await);
                }

                let delivered = DeliveredStepRecord {
                    pipeline_id: ctx.input.pipeline_id.clone(),
                    target_id,
                    device_alias,
                    release_id,
                    source_commit,
                    ci_run_id: ctx.input.ci_run_id,
                    ci_run_attempt: ctx.input.ci_run_attempt,
                    marketing_version,
                    build_number,
                    unsigned_sha256,
                    evidence_sha256,
                    unsigned_bytes: prepared.unsigned_bytes,
                    status,
                    signed_sha256,
                    app_launched,
                    attempt,
                };
                tracing::info!(
                    id = %ctx.operation_id,
                    pipeline = %ctx.input.pipeline_id,
                    target_id = %delivered.target_id,
                    device_alias = %delivered.device_alias,
                    node = %ctx.target_node,
                    commit = %ctx.input.source_commit,
                    build = %delivered.build_number,
                    version = %delivered.marketing_version,
                    status = %delivered.status,
                    attempt,
                    "completed iOS delivery deliver phase"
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
                    .unwrap_or("iOS delivery deliver phase failed");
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
                        pipeline = %ctx.input.pipeline_id,
                        commit = %ctx.input.source_commit,
                        attempt,
                        error_code = code,
                        delay_secs = delay.as_secs(),
                        "iOS delivery deliver settled with transient error; advancing step after backoff"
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
                    // Allow at most ONE bounded recovery step through the delivery host's worker
                    // ledger: it replays `AlreadyInstalled` when confirmed or fails closed with
                    // `ios_delivery.deliver_failed` on ambiguous state (never blindly re-signing).
                    let already_recovered =
                        operations::load_step(STEP_DELIVER_INTERRUPTED_RECOVERY)
                            .await
                            .map_err(|err| JobError::coded("ios_delivery.db_error", err))?
                            .is_some();
                    if already_recovered {
                        return Err(fail_and_audit(
                            ctx.operation_id,
                            ctx.input,
                            error_code::DELIVER_FAILED,
                            "iOS delivery was interrupted again during worker-ledger recovery; refusing further automatic retries".into(),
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
                    .map_err(|err| JobError::coded("ios_delivery.db_error", err))?;
                    record_settled_transient("deliver", attempt, code).await?;
                    uncertain_replays = 0;
                    let delay = ctx.backoff.delay_for(wait_index);
                    wait_index = wait_index.saturating_add(1);
                    tracing::warn!(
                        id = %ctx.operation_id,
                        pipeline = %ctx.input.pipeline_id,
                        node = %ctx.target_node,
                        commit = %ctx.input.source_commit,
                        attempt,
                        delay_secs = delay.as_secs(),
                        "iOS delivery interrupted on delivery host; scheduling single worker-ledger recovery step after backoff"
                    );
                    let _ =
                        record_operation_transient(ctx.operation_id, ctx.input, code, msg).await;
                    wait_for_retry_or_return(ctx, delay, LockWatch::Ignore, WakePolicy::Backoff)
                        .await?;
                    continue;
                }
                // Permanent failure (including deliver_failed / policy / evidence): never silently
                // re-sign or retry.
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
                // same stable order ID so the delivery host's journal replays or refuses ambiguous
                // re-signing.
                uncertain_replays = uncertain_replays.saturating_add(1);
                if uncertain_replays > ctx.backoff.max_uncertain_replays {
                    return Err(fail_and_audit(
                        ctx.operation_id,
                        ctx.input,
                        err.code(),
                        format!(
                            "iOS delivery deliver uncertain replay limit ({}) exceeded: {}",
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
                    pipeline = %ctx.input.pipeline_id,
                    commit = %ctx.input.source_commit,
                    attempt,
                    replay = uncertain_replays,
                    error_code = err.code(),
                    delay_secs = delay.as_secs(),
                    "iOS delivery deliver outcome uncertain; replaying same stable order ID after backoff"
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
    input: &IosOperationInput,
    revalidate: &mut R,
) -> Result<RevalidationOutcome, JobError>
where
    R: FnMut(String, u64, u32, u64) -> RF + Send,
    RF: Future<Output = crate::github::Result<PipelineRevalidation>> + Send,
{
    match revalidate(
        input.source_commit.clone(),
        input.ci_run_id,
        input.ci_run_attempt,
        input.ci_artifact_id,
    )
    .await
    {
        Ok(PipelineRevalidation::Eligible {
            inspection,
            candidate,
        }) => {
            let scoped_device = input.device_node.as_deref();
            if let Some(newer) = newer_or_equal_delivered_on_branch_for_device(
                &input.pipeline_id,
                scoped_device,
                &inspection,
                &input.source_commit,
                input.force,
            )
            .await
            .map_err(|err| JobError::coded("ios_delivery.db_error", operations::db_err(err)))?
            {
                let msg = format!(
                    "iOS commit {} for pipeline {} was superseded by already-delivered commit {newer}",
                    input.source_commit, input.pipeline_id
                );
                super::automation::wake().await;
                return Err(fail_and_audit(operation_id, input, ERROR_SUPERSEDED, msg).await);
            }
            Ok(RevalidationOutcome::Eligible(candidate))
        }
        Ok(PipelineRevalidation::Superseded { newer_commit, .. }) => {
            let msg = format!(
                "iOS commit {} for pipeline {} was superseded by newer verified commit {newer_commit}",
                input.source_commit, input.pipeline_id
            );
            super::automation::wake().await;
            Err(fail_and_audit(operation_id, input, ERROR_SUPERSEDED, msg).await)
        }
        Ok(PipelineRevalidation::Ineligible { code, message }) => {
            Err(fail_and_audit(operation_id, input, code, message).await)
        }
        Err(GitHubError::Invalid(what)) => Err(fail_and_audit(
            operation_id,
            input,
            error_code::POLICY_VIOLATION,
            format!("invalid iOS delivery revalidation configuration: {what}"),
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
    RF: Future<Output = crate::github::Result<PipelineRevalidation>> + Send,
{
    let open = (ctx.gate_open)()
        .await
        .map_err(|err| JobError::coded("ios_delivery.db_error", operations::db_err(err)))?;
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
                pipeline = %ctx.input.pipeline_id,
                commit = %ctx.input.source_commit,
                %err,
                delay_secs = delay.as_secs(),
                "transient GitHub failure revalidating iOS delivery eligibility; backing off"
            );
            wait_for_retry_or_return(ctx, delay, LockWatch::Ignore, WakePolicy::Backoff).await?;
            Ok(None)
        }
    }
}

/// Verifies delivery host readiness and atomically claims both [`delivery_lock_key`] and
/// [`delivery_node_lock_key`] (`Node:<node>`) for one active phase dispatch.
///
/// Holding `Node:<node>` alongside `delivery_lock_key` prevents fleet `tool.update` from
/// restarting the delivery host's agent mid-phase while leaving unrelated nodes unblocked. Callers
/// drop the returned claim immediately after the phase order returns so locks are never held
/// across backoff intervals or phase transitions.
async fn acquire_host_for_dispatch(
    app_state: &AppState,
    operation_id: Uuid,
    target_node: &str,
    input: &IosOperationInput,
) -> Result<HostAcquire, JobError> {
    let expected_agent = effective_target_agent_sha(input)
        .await
        .map_err(|err| JobError::coded("ios_delivery.db_error", operations::db_err(err)))?;
    match check_delivery_host_ready(
        app_state,
        target_node,
        input.target_id.as_str(),
        &input.device_alias,
        expected_agent.as_deref(),
    )
    .await
    .map_err(|err| JobError::coded("ios_delivery.db_error", operations::db_err(err)))?
    {
        DeliveryHostReadiness::Ready => {
            match app_state.locks.try_claim([
                delivery_lock_key(target_node),
                delivery_node_lock_key(target_node)
                    .await
                    .map_err(operations::db_err)?,
            ]) {
                Ok(claim) => {
                    // Close the TOCTOU window between readiness and lock acquisition against any
                    // database-recorded node operation on the delivery host.
                    let node_op_running = db::has_running_node_operation(target_node)
                        .await
                        .map_err(|err| {
                            JobError::coded("ios_delivery.db_error", operations::db_err(err))
                        })?;
                    if node_op_running {
                        drop(claim);
                        return Ok(HostAcquire::Retry {
                            watch_locks: LockWatch::Release,
                        });
                    }
                    Ok(HostAcquire::Ready(claim))
                }
                Err(_) => Ok(HostAcquire::Retry {
                    watch_locks: LockWatch::Release,
                }),
            }
        }
        DeliveryHostReadiness::NotRegistered => Err(fail_and_audit(
            operation_id,
            input,
            error_code::HOST_REFUSED,
            format!("iOS delivery host {target_node} is no longer registered"),
        )
        .await),
        DeliveryHostReadiness::HostRefused(msg) => {
            Err(fail_and_audit(operation_id, input, error_code::HOST_REFUSED, msg).await)
        }
        DeliveryHostReadiness::Offline(msg) => {
            let _ = record_operation_transient(operation_id, input, "node.offline", &msg).await;
            Ok(HostAcquire::Retry {
                watch_locks: LockWatch::Ignore,
            })
        }
        DeliveryHostReadiness::AgentOutdated(msg) => {
            let _ = record_operation_transient(
                operation_id,
                input,
                "ios_delivery.agent_outdated",
                &msg,
            )
            .await;
            Ok(HostAcquire::Retry {
                watch_locks: LockWatch::Release,
            })
        }
        DeliveryHostReadiness::BusyNode | DeliveryHostReadiness::BusyDelivery => {
            Ok(HostAcquire::Retry {
                watch_locks: LockWatch::Release,
            })
        }
    }
}

/// Sends one typed sealed [`IosDeliveryOrder`] to `target_node` using its deterministic step order
/// ID (`<operation>.macos.ios-delivery.<step>`), preserving the distinction between uncertain
/// transport/timeout errors (`Err`) and settled agent receipts (`Ok(ActionResult)`).
async fn send_delivery_step(
    app_state: &AppState,
    target_node: &str,
    step: &str,
    order: &IosDeliveryOrder,
) -> Result<orbit_proto::ActionResult, JobError> {
    let params = serde_json::to_value(order).map_err(|err| {
        JobError::coded(
            error_code::VALIDATION_FAILED,
            format!("serialize IosDeliveryOrder: {err}"),
        )
    })?;
    let order_id = operations::step_order_id(action::MACOS_IOS_DELIVERY, step);
    operations::send_order_receipt(
        app_state,
        target_node,
        action::MACOS_IOS_DELIVERY,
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
            .map_err(|err| JobError::coded("ios_delivery.db_error", err))?;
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
    .map_err(|err| JobError::coded("ios_delivery.db_error", err))
}

/// Waits up to `delay` with NO delivery locks held, waking immediately if the delivery host
/// transitions online or updates its `runtime_version`, if a watched lock releases, or if the
/// Operation is cancelled.
///
/// Under [`WakePolicy::Backoff`], `ios_delivery_wake()` notifications only revalidate whether the
/// operation was superseded/ineligible (settling promptly if so) and never bypass the backoff
/// deadline to re-dispatch early. Under [`WakePolicy::GateClosed`], `ios_delivery_wake()` rechecks
/// the automation gate and returns promptly once it opens.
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
    RF: Future<Output = crate::github::Result<PipelineRevalidation>> + Send,
{
    let PhaseContext {
        app_state,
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
    let was_online = app_state.presence.is_online(target_node);
    let prev_runtime = app_state
        .presence
        .online_agent(target_node)
        .and_then(|hb| hb.runtime_version);
    let mut lock_releases =
        (watch_locks == LockWatch::Release).then(|| app_state.locks.releases(Some(delay)));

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
                    let now_online = app_state.presence.is_online(target_node);
                    let now_runtime = app_state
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
                    if !app_state.locks.held(
                        &delivery_node_lock_key(target_node)
                            .await
                            .map_err(operations::db_err)?,
                    )
                        && !app_state.locks.held(&delivery_lock_key(target_node))
                    {
                        return Ok(());
                    }
                }
                () = wake.notified() => {
                    let open = gate_open()
                        .await
                        .map_err(|err| JobError::coded("ios_delivery.db_error", operations::db_err(err)))?;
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
                                        pipeline = %input.pipeline_id,
                                        commit = %input.source_commit,
                                        %err,
                                        "transient GitHub failure during iOS delivery backoff wake revalidation; continuing backoff"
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

async fn effective_target_agent_sha(input: &IosOperationInput) -> db::Result<Option<String>> {
    let latest: Option<String> =
        db::sql("SELECT last_rolled_out_agent_sha FROM hub_fleet_rollout WHERE id = 1")?
            .select_one()
            .await?
            .map(|row| row.try_get::<Option<String>>(0))
            .transpose()?
            .flatten();
    Ok(latest
        .filter(|sha| is_valid_source_commit(sha))
        .or_else(|| input.target_agent_sha.clone()))
}

async fn open_ios_delivery_operation(pipeline_id: &str) -> db::Result<Option<Uuid>> {
    let id: Option<String> = db::sql(
        "SELECT id FROM operations
         WHERE kind = ?1
           AND status IN ('queued', 'running')
           AND json_extract(params, '$.pipeline_id') = ?2
         ORDER BY rowid DESC LIMIT 1",
    )?
    .bind(kinds::MACOS_IOS_DELIVERY)
    .bind(pipeline_id)
    .scalar()
    .await?;
    Ok(id.and_then(|s| s.parse().ok()))
}

async fn open_ios_delivery_operation_for_device(
    pipeline_id: &str,
    device_alias: &str,
) -> db::Result<Option<Uuid>> {
    let id: Option<String> = db::sql(
        "SELECT id FROM operations
         WHERE kind = ?1
           AND status IN ('queued', 'running')
           AND json_extract(params, '$.pipeline_id') = ?2
           AND json_extract(params, '$.device_alias') = ?3
         ORDER BY rowid DESC LIMIT 1",
    )?
    .bind(kinds::MACOS_IOS_DELIVERY)
    .bind(pipeline_id)
    .bind(device_alias)
    .scalar()
    .await?;
    Ok(id.and_then(|s| s.parse().ok()))
}

/// Returns the settlement timestamp of the most recent succeeded `macos.ios_delivery` operation for
/// `pipeline_id`, or `None` when this pipeline has never been delivered yet.
async fn last_successful_delivery_at(pipeline_id: &str) -> db::Result<Option<DateTime<Utc>>> {
    let row = db::sql(
        "SELECT COALESCE(finished_at, created_at)
         FROM operations
         WHERE kind = ?1
           AND status = 'succeeded'
           AND json_extract(params, '$.pipeline_id') = ?2
         ORDER BY COALESCE(finished_at, created_at) DESC, rowid DESC
         LIMIT 1",
    )?
    .bind(kinds::MACOS_IOS_DELIVERY)
    .bind(pipeline_id)
    .select_one()
    .await?;
    match row {
        Some(row) => db::opt_time(&row, 0),
        None => Ok(None),
    }
}

async fn last_successful_delivery_at_for_device(
    pipeline_id: &str,
    device_alias: &str,
) -> db::Result<Option<DateTime<Utc>>> {
    let row = db::sql(
        "SELECT COALESCE(finished_at, created_at)
         FROM operations
         WHERE kind = ?1
           AND status = 'succeeded'
           AND json_extract(params, '$.pipeline_id') = ?2
           AND json_extract(params, '$.device_alias') = ?3
         ORDER BY COALESCE(finished_at, created_at) DESC, rowid DESC
         LIMIT 1",
    )?
    .bind(kinds::MACOS_IOS_DELIVERY)
    .bind(pipeline_id)
    .bind(device_alias)
    .select_one()
    .await?;
    match row {
        Some(row) => db::opt_time(&row, 0),
        None => Ok(None),
    }
}

fn cooldown_deadline_from(
    delivered_at: Option<DateTime<Utc>>,
    now_utc: DateTime<Utc>,
    now_instant: tokio::time::Instant,
    cooldown: Duration,
) -> Option<tokio::time::Instant> {
    if cooldown.is_zero() {
        return None;
    }
    let delivered_at = delivered_at?;
    if now_utc < delivered_at {
        return None;
    }
    let cooldown_delta = TimeDelta::from_std(cooldown).ok()?;
    let elapsed = now_utc - delivered_at;
    if elapsed >= cooldown_delta {
        return None;
    }
    let remaining = (cooldown_delta - elapsed).to_std().ok()?;
    (!remaining.is_zero())
        .then(|| now_instant.checked_add(remaining))
        .flatten()
}

/// Computes the monotonic deadline until the per-pipeline post-delivery cooldown expires, or
/// `None` when no prior delivery exists, the stored `delivered_at` is skewed into the future
/// (`now_utc < delivered_at`), or the cooldown has already elapsed.
async fn cooldown_deadline(
    pipeline_id: &str,
    now_utc: DateTime<Utc>,
    now_instant: tokio::time::Instant,
    cooldown: Duration,
) -> db::Result<Option<tokio::time::Instant>> {
    if cooldown.is_zero() {
        return Ok(None);
    }
    let delivered_at = last_successful_delivery_at(pipeline_id).await?;
    Ok(cooldown_deadline_from(
        delivered_at,
        now_utc,
        now_instant,
        cooldown,
    ))
}

/// Returns a previously succeeded commit for `pipeline_id` if it equals or descends from
/// `candidate_commit` on `inspection.main_commits`, preventing any older commit from superseding a
/// newer delivered build.
async fn newer_or_equal_delivered_on_branch(
    pipeline_id: &str,
    inspection: &SigningInspection,
    candidate_commit: &str,
) -> db::Result<Option<String>> {
    newer_or_equal_delivered_on_branch_for_device(
        pipeline_id,
        None,
        inspection,
        candidate_commit,
        false,
    )
    .await
}

async fn newer_or_equal_delivered_on_branch_for_device(
    pipeline_id: &str,
    device_alias: Option<&str>,
    inspection: &SigningInspection,
    candidate_commit: &str,
    allow_equal: bool,
) -> db::Result<Option<String>> {
    let rows = if let Some(alias) = device_alias {
        db::sql(
            "SELECT json_extract(params, '$.source_commit')
             FROM operations
             WHERE kind = ?1
               AND status = 'succeeded'
               AND json_extract(params, '$.pipeline_id') = ?2
               AND json_extract(params, '$.device_alias') = ?3
             ORDER BY rowid DESC LIMIT 64",
        )?
        .bind(kinds::MACOS_IOS_DELIVERY)
        .bind(pipeline_id)
        .bind(alias)
        .select()
        .await?
    } else {
        db::sql(
            "SELECT json_extract(params, '$.source_commit')
             FROM operations
             WHERE kind = ?1
               AND status = 'succeeded'
               AND json_extract(params, '$.pipeline_id') = ?2
             ORDER BY rowid DESC LIMIT 64",
        )?
        .bind(kinds::MACOS_IOS_DELIVERY)
        .bind(pipeline_id)
        .select()
        .await?
    };
    for row in rows {
        let Some(delivered): Option<String> = row.try_get(0)? else {
            continue;
        };
        if allow_equal && delivered == candidate_commit {
            continue;
        }
        if delivered == candidate_commit
            || inspection.is_same_or_descendant_on_main(&delivered, candidate_commit)
        {
            return Ok(Some(delivered));
        }
    }
    Ok(None)
}

async fn resolve_tool_for_input(input: &IosOperationInput) -> db::Result<Option<tools::Tool>> {
    if let Some(tool_id) = input.tool_id
        && let Some(tool) = tools::get(tool_id).await?
    {
        return Ok(Some(tool));
    }
    if let (Some(device_node), Some(package)) =
        (input.device_node.as_deref(), input.package.as_deref())
    {
        return tools::find_orbit_app(device_node, package).await;
    }
    Ok(None)
}

async fn sync_tool_installed(input: &IosOperationInput, now: DateTime<Utc>) {
    match resolve_tool_for_input(input).await {
        Ok(Some(tool)) => {
            if let Err(err) =
                tools::mark_orbit_app_installed(tool.id, &input.source_commit, None, false, now)
                    .await
            {
                tracing::warn!(
                    tool_id = tool.id,
                    node = %tool.node,
                    package = %tool.package,
                    %err,
                    "failed to write back installed status for iOS Orbit app tool"
                );
            }
        }
        Ok(None) => {}
        Err(err) => {
            tracing::warn!(
                pipeline = %input.pipeline_id,
                device = %input.device_alias,
                %err,
                "failed to resolve iOS Orbit app tool on delivery success"
            );
        }
    }
}

async fn sync_tool_on_error(input: &IosOperationInput, err: &JobError, now: DateTime<Utc>) {
    let tool = match resolve_tool_for_input(input).await {
        Ok(Some(tool)) => tool,
        Ok(None) => return,
        Err(db_err) => {
            tracing::warn!(
                pipeline = %input.pipeline_id,
                device = %input.device_alias,
                err = %db_err,
                "failed to resolve iOS Orbit app tool on delivery error"
            );
            return;
        }
    };
    if err.code() == ERROR_SUPERSEDED || err.code() == orbit_proto::rpc::CANCELLED {
        if let Err(db_err) =
            tools::release_interrupted_orbit_app(&tool.node, &tool.package, now).await
        {
            tracing::warn!(
                tool_id = tool.id,
                node = %tool.node,
                package = %tool.package,
                err = %db_err,
                "failed to release superseded/cancelled iOS Orbit app tool"
            );
        }
        return;
    }
    let verb = if tool.installed_version.is_some() {
        "update"
    } else {
        "install"
    };
    if let Err(db_err) =
        tools::mark_orbit_app_failed(tool.id, &input.source_commit, verb, err.code(), now).await
    {
        tracing::warn!(
            tool_id = tool.id,
            node = %tool.node,
            package = %tool.package,
            err = %db_err,
            "failed to write back failed status for iOS Orbit app tool"
        );
    }
}

async fn fail_and_audit(
    operation_id: Uuid,
    input: &IosOperationInput,
    code: &str,
    message: String,
) -> JobError {
    let redacted = orbit_redact::redact_credentials(&message);
    tracing::warn!(
        id = %operation_id,
        pipeline = %input.pipeline_id,
        target_id = %input.target_id,
        device_alias = %input.device_alias,
        commit = %input.source_commit,
        run_id = input.ci_run_id,
        run_attempt = input.ci_run_attempt,
        error_code = code,
        message = %redacted,
        "iOS delivery settled without install"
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
        target_type: Some("ios_delivery".into()),
        target_id: Some(input.release_id.clone()),
        operation_id: Some(operation_id.to_string()),
        duration_ms: 0,
        properties: json!({
            "pipeline_id": input.pipeline_id,
            "target_id": input.target_id.as_str(),
            "device_alias": input.device_alias,
            "repository": input.repository,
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
    input: &IosOperationInput,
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
        target_type: Some("ios_delivery".into()),
        target_id: Some(input.release_id.clone()),
        operation_id: Some(operation_id.to_string()),
        duration_ms: 0,
        properties: json!({
            "pipeline_id": delivered.pipeline_id,
            "target_id": delivered.target_id.as_str(),
            "device_alias": delivered.device_alias,
            "repository": input.repository,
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
    input: &IosOperationInput,
    code: &str,
    message: &str,
) -> db::Result<()> {
    let existing: Option<i64> = db::sql(
        "SELECT 1 FROM activities
         WHERE command = ?1
           AND target_type = 'ios_delivery'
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
        target_type: Some("ios_delivery".into()),
        target_id: Some(input.release_id.clone()),
        operation_id: Some(operation_id.to_string()),
        duration_ms: 0,
        properties: json!({
            "pipeline_id": input.pipeline_id,
            "target_id": input.target_id.as_str(),
            "device_alias": input.device_alias,
            "repository": input.repository,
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
    pipeline: &ReleasePipeline,
    ios_cfg: &PipelineIosDelivery,
    target_node: Option<&str>,
    error: &SigningVerificationError,
) -> db::Result<()> {
    let target_id = format!(
        "{}-{}",
        ios_cfg.target_id,
        error.source_commit.as_deref().unwrap_or("unknown")
    );
    let existing: Option<i64> = db::sql(
        "SELECT 1 FROM activities
         WHERE command = ?1
           AND target_type = 'ios_delivery'
           AND target_id = ?2
           AND error_code = ?3
           AND coalesce(json_extract(properties, '$.pipeline_id'), '') = ?4
           AND coalesce(json_extract(properties, '$.ci_run_id'), -1) = ?5
           AND coalesce(json_extract(properties, '$.ci_run_attempt'), -1) = ?6
           AND json_extract(properties, '$.outcome') = 'rejected'
         LIMIT 1",
    )?
    .bind(AUDIT_COMMAND)
    .bind(&target_id)
    .bind(error.code)
    .bind(pipeline.id.as_str())
    .bind(error.run_id.unwrap_or(-1))
    .bind(error.run_attempt.map(i64::from).unwrap_or(-1))
    .scalar()
    .await?;
    if existing.is_some() {
        return Ok(());
    }

    tracing::warn!(
        pipeline = %pipeline.id,
        commit = error.source_commit.as_deref().unwrap_or("unknown"),
        run_id = error.run_id,
        run_attempt = error.run_attempt,
        error_code = error.code,
        message = %error.message,
        "rejected CI iOS candidate during provenance verification"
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
        target_type: Some("ios_delivery".into()),
        target_id: Some(target_id),
        operation_id: None,
        duration_ms: 0,
        properties: json!({
            "pipeline_id": pipeline.id.as_str(),
            "target_id": ios_cfg.target_id.as_str(),
            "device_alias": ios_cfg.device_alias,
            "repository": pipeline.source.repository,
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
    reason = "internal iOS delivery audit deduplication helper"
)]
async fn record_audit_if_new(
    pipeline: &ReleasePipeline,
    ios_cfg: &PipelineIosDelivery,
    device_alias: &str,
    target_node: Option<&str>,
    candidate: &VerifiedCiSigningInput,
    key: &str,
    outcome: &'static str,
    status: &'static str,
    code: Option<&str>,
    message: Option<&str>,
    operation_id: Option<Uuid>,
) -> db::Result<()> {
    let target_id = format!("{}-{}", ios_cfg.target_id, candidate.source_commit);
    let existing: Option<i64> = db::sql(
        "SELECT 1 FROM activities
         WHERE command = ?1
           AND target_type = 'ios_delivery'
           AND target_id = ?2
           AND coalesce(error_code, '') = ?3
           AND coalesce(json_extract(properties, '$.pipeline_id'), '') = ?4
           AND json_extract(properties, '$.ci_run_id') = ?5
           AND json_extract(properties, '$.ci_run_attempt') = ?6
           AND json_extract(properties, '$.outcome') = ?7
           AND coalesce(json_extract(properties, '$.device_alias'), '') = ?8
         LIMIT 1",
    )?
    .bind(AUDIT_COMMAND)
    .bind(&target_id)
    .bind(code.unwrap_or(""))
    .bind(pipeline.id.as_str())
    .bind(candidate.run_id)
    .bind(i64::from(candidate.run_attempt))
    .bind(outcome)
    .bind(device_alias)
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
        target_type: Some("ios_delivery".into()),
        target_id: Some(target_id),
        operation_id: operation_id.map(|id| id.to_string()),
        duration_ms: 0,
        properties: json!({
            "pipeline_id": pipeline.id.as_str(),
            "target_id": ios_cfg.target_id.as_str(),
            "device_alias": device_alias,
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
#[path = "ios_delivery_tests.rs"]
mod tests;
