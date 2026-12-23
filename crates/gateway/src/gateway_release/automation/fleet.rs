//! Fleet rollout planning and its durable converge outcome.

use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use orbit_gateway_core::{
    api::constant_time_eq,
    db::{
        activities::{self, NewActivity},
        idempotency as idb,
    },
    release_assets::DARWIN_ASSET_NOT_READY,
};
use orbit_proto::{
    InstallOutcome,
    macos_signing::{Sha256Hex, is_valid_source_commit},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::time::Instant;
use uuid::Uuid;

use crate::{
    AppState,
    api::{self, ApiError, ApiResult, converge},
    db::{
        self, Operation, Result,
        tools::{self, Release, Tool},
    },
    gateway_release::macos_signing::auto::{
        DARWIN_APP_BUNDLE_CAPABLE_COMMIT, MACOS_FIXED_PATH_AUDIT_COMMAND,
        TRUSTED_BASELINE_SIGNER_COMMIT,
    },
    github::release::Platform,
    locks::{Key, ResourceKind},
    operations,
};

use super::{Gate, Work, decode, json_error, promoted};

/// Canonical canary macOS host that must be healthy, confirmed, and migrated before `mini`.
/// Environment variable configuring comma-separated canary macOS node names that must be
/// healthy, confirmed, and migrated before the signing node updates its Technician. Empty by
/// default (no hardcoded canary gate).
pub(crate) const ENV_CANARY_MAC_NODES: &str = "ORBIT_CANARY_MAC_NODES";

#[cfg(test)]
tokio::task_local! {
    static TEST_CANARY_MAC_NODES: Vec<String>;
}

#[cfg(test)]
pub(crate) async fn with_test_canary_mac_nodes<F: std::future::Future>(
    nodes: &[&str],
    fut: F,
) -> F::Output {
    let owned = nodes.iter().map(|s| (*s).to_owned()).collect();
    TEST_CANARY_MAC_NODES.scope(owned, fut).await
}

/// Returns the configured canary macOS nodes from [`ENV_CANARY_MAC_NODES`], or an empty list when
/// unset.
#[must_use]
pub(crate) fn configured_canary_mac_nodes() -> Vec<String> {
    #[cfg(test)]
    if let Ok(overridden) = TEST_CANARY_MAC_NODES.try_with(Clone::clone) {
        return overridden;
    }
    std::env::var(ENV_CANARY_MAC_NODES)
        .ok()
        .map(|raw| {
            raw.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// Maximum bounded recovery retries per `(node, sha)` across all macOS `tool.update` attempts
/// when interrupted by a Gateway restart, transient disconnect, unconfirmed swap, or busy helper.
const MAX_INTERRUPTED_MACOS_RETRIES: usize = 3;

/// Bounded cooldown before retrying any retryable macOS `tool.update` failure so an interrupted
/// or unconfirmed pass (or lingering `13e0444d` swap LaunchDaemon) never enters a hot loop.
const MACOS_RETRY_COOLDOWN: Duration = Duration::from_secs(5);

/// Cooldown before retrying when GitHub ancestry proof for initial macOS fixed-path migration
/// fails transiently (defers safely with retry rather than falling into permanent `Idle`).
const MIGRATION_CHECK_RETRY_COOLDOWN: Duration = Duration::from_secs(60);

/// Backoff for a live development replica transfer on a node.
const REPLICA_TRANSFER_RETRY_DELAYS: [Duration; 3] = [
    Duration::from_secs(30),
    Duration::from_secs(60),
    Duration::from_secs(120),
];

/// Allow a full `instance.check` plus ten minutes for the order to finish draining.
const ACTIVE_ORDER_RETRY_DELAY: Duration = Duration::from_secs(60);
const ACTIVE_ORDER_RETRIES: usize = (orbit_proto::instance_check::CHECK_BUDGET.as_secs() + 10 * 60)
    .div_ceil(ACTIVE_ORDER_RETRY_DELAY.as_secs()) as usize;

/// Backoff delays before retrying a failed fleet rollout on the same commit target.
/// Two retries follow the first failed attempt (3 total consecutive attempts before pausing).
const TRANSIENT_FAILURE_RETRY_DELAYS: [Duration; 2] =
    [Duration::from_secs(60), Duration::from_secs(5 * 60)];

/// The busy agent swap code ([`operations::tools::AGENT_UPDATE_BUSY`]).
const BUSY_SWAP: &str = operations::tools::AGENT_UPDATE_BUSY;

const REPLICA_TRANSFER: &str = orbit_proto::BusyReason::ReplicaTransfer.as_str();
const ACTIVE_ORDERS: &str = orbit_proto::BusyReason::ActiveOrders.as_str();

fn retryable_swap(code: &str, reason: Option<&str>) -> bool {
    code == BUSY_SWAP && reason.and_then(swap_retry_delays).is_some()
}

fn swap_retry_delays(reason: &str) -> Option<&'static [Duration]> {
    match reason {
        REPLICA_TRANSFER => Some(&REPLICA_TRANSFER_RETRY_DELAYS),
        ACTIVE_ORDERS => Some(&[ACTIVE_ORDER_RETRY_DELAY; ACTIVE_ORDER_RETRIES]),
        _ => None,
    }
}

/// A node that waited for a first agent change that failed in the same converge.
const CONVERGE_HELD: &str = "node.converge_held";

/// The caller and scope of each busy-swap retry's `Idempotency-Key`.
const RETRY_CALLER: &str = "gateway";
const RETRY_SCOPE: &str = "gateway.release-automation.fleet-retry";

/// Audit path recorded alongside [`MACOS_FIXED_PATH_AUDIT_COMMAND`].
const MIGRATION_AUDIT_PATH: &str = "/api/v1/gateway/release-automation";

/// Result of proving whether a target commit is eligible for initial macOS fixed-path migration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MigrationEligibility {
    /// Target commit equals [`DARWIN_FIXED_PATH_CAPABLE_COMMIT`] or is a proven descendant on
    /// protected `refs/heads/main`.
    Eligible,
    /// Target commit is proven not eligible (pre-migration, off-main, squashed, or baseline).
    Ineligible,
    /// Transient source/GitHub failure while checking ancestry; defer with bounded retry.
    RetryableError,
}

/// Verified agent release pin resolved for one platform.
///
/// For `Platform::DarwinArm64`, `binary_sha256` MUST carry the verified retained signed executable
/// SHA-256 (distinct from `release.sha256`, which is the signed tarball SHA-256), and
/// `signing_input_sha256` the unsigned Apple signing-input digest its retained signing Operation
/// bound (distinct from both).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ResolvedPin {
    pub release: Release,
    pub binary_sha256: Option<String>,
    pub signing_input_sha256: Option<String>,
    platform: Platform,
}

impl ResolvedPin {
    pub(super) fn linux(release: Release) -> Self {
        Self {
            release,
            binary_sha256: None,
            signing_input_sha256: None,
            platform: Platform::LinuxX86_64,
        }
    }

    pub(super) fn darwin(release: Release, binary_sha256: String) -> Self {
        Self {
            release,
            binary_sha256: Some(binary_sha256),
            signing_input_sha256: None,
            platform: Platform::DarwinArm64,
        }
    }

    /// The unsigned signing-input digest the retained signing provenance bound to this pin.
    pub(super) fn with_signing_input(mut self, sha256: String) -> Self {
        self.signing_input_sha256 = Some(sha256);
        self
    }

    pub(super) fn is_app_bundle(&self) -> bool {
        self.release.source == orbit_gateway_core::release_assets::DARWIN_APP_BUNDLE_SOURCE
    }
}

/// Snapshot of a macOS node's presence state used to wake release automation without polling when
/// `nick` or `mini` comes online, finishes a swap, or changes running revision/digest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct NodePresenceSnapshot {
    pub online: bool,
    pub runtime_version: Option<String>,
    pub sha256: Option<String>,
    pub install_id: Option<Uuid>,
    pub install_outcome: Option<InstallOutcome>,
}

pub(super) fn snapshot_node_presence(gateway: &AppState, node: &str) -> NodePresenceSnapshot {
    match gateway.presence.online_agent(node) {
        Some(hb) => NodePresenceSnapshot {
            online: true,
            runtime_version: hb.runtime_version,
            sha256: hb.sha256,
            install_id: hb.install.as_ref().map(|install| install.id),
            install_outcome: hb.install.as_ref().map(|install| install.outcome),
        },
        None => NodePresenceSnapshot {
            online: false,
            runtime_version: None,
            sha256: None,
            install_id: None,
            install_outcome: None,
        },
    }
}

/// Non-blocking wait posture for macOS agent rollouts when Linux is already current.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum MacosWait {
    /// No macOS rollout work is waiting.
    Idle,
    /// One or more macOS nodes are busy with an active swap/update, CI Scale Set job, signing
    /// run, Polar release, or waiting for canary `nick` presence/health or helper-exit cooldown;
    /// wake on lock release, presence change, or cooldown deadline.
    Wait {
        nodes: Vec<String>,
        presence: Vec<(String, NodePresenceSnapshot)>,
        deadline: Option<Instant>,
    },
    /// Darwin signed archive is not yet ready (`DARWIN_ASSET_NOT_READY`, `retryable: true`);
    /// automation should proceed to signing reconciliation and recheck once signed.
    DeferredRetryable,
}

#[derive(Debug)]
pub(super) struct RolloutOutcome {
    pub work: Work,
    pub macos_wait: MacosWait,
    /// The Technician commit macOS agents take: the promoted `technician-darwin-arm64` entry's
    /// `built_at` under a promotion, otherwise the selected agent commit.
    pub darwin_sha: Option<String>,
}

#[derive(Debug, Serialize)]
pub(super) struct State {
    last_rolled_out_gateway_sha: Option<String>,
    pub(super) last_rolled_out_agent_sha: Option<String>,
    latest: Option<Rollout>,
}

impl State {
    pub(super) fn gateway_changed(&self, sha: &str) -> bool {
        self.last_rolled_out_gateway_sha.as_deref() != Some(sha)
    }

    /// Whether the last fleet converge that succeeded for this Gateway and agent target reached every one of
    /// `nodes`. A node that was offline then, or joined since, is not covered: on its next presence it is planned
    /// again from its own report, so a fleet-wide "nothing changed" never skips it.
    fn covers(&self, gateway_sha: &str, agent_sha: Option<&str>, nodes: &[String]) -> bool {
        self.latest.as_ref().is_some_and(|latest| {
            latest.status == Status::Succeeded
                && latest.gateway_sha == gateway_sha
                && latest.agent_sha.as_deref() == agent_sha
                && nodes.iter().all(|node| latest.nodes.contains(node))
        })
    }

    pub(super) fn latest_agent_sha(&self) -> Option<&str> {
        self.latest
            .as_ref()
            .and_then(|rollout| rollout.agent_sha.as_deref())
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Rollout {
    status: Status,
    operation_id: Option<Uuid>,
    gateway_sha: String,
    agent_sha: Option<String>,
    nodes: Vec<String>,
    started_at: DateTime<Utc>,
    finished_at: Option<DateTime<Utc>>,
    error_code: Option<String>,
    message: Option<String>,
    /// Each fleet converge of a busy-swap sequence for this target, in order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    attempts: Vec<Attempt>,
    /// Total busy-swap retries per node for this target. The attempts record each cause.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    retries: BTreeMap<String, usize>,
    /// When a [`Status::Deferred`] attempt retries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    next_retry_at: Option<DateTime<Utc>>,
}

/// One fleet converge of a busy-swap sequence: the structured outcome of each node that failed or
/// was held.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
struct Attempt {
    operation_id: Uuid,
    finished_at: DateTime<Utc>,
    error_code: String,
    nodes: BTreeMap<String, AttemptNode>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
struct AttemptNode {
    error_code: String,
    busy_reason: Option<String>,
    held_by: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Status {
    Busy,
    Running,
    /// Waits until `next_retry_at` to retry a busy agent swap.
    Deferred,
    Succeeded,
    Failed,
}

impl Rollout {
    fn new(gateway_sha: &str, agent_sha: Option<&str>, nodes: Vec<String>) -> Self {
        Self {
            status: Status::Running,
            operation_id: None,
            gateway_sha: gateway_sha.to_owned(),
            agent_sha: agent_sha.map(str::to_owned),
            nodes,
            started_at: Utc::now(),
            finished_at: None,
            error_code: None,
            message: None,
            attempts: Vec::new(),
            retries: BTreeMap::new(),
            next_retry_at: None,
        }
    }

    /// A new attempt for the same target keeps the retries its nodes already used, so a resume,
    /// an enable or a changed pin never resets the budget of a verified release.
    fn continuing(mut self, latest: Option<&Self>) -> Self {
        if let Some(latest) = latest.filter(|latest| {
            latest.status != Status::Succeeded
                && latest.gateway_sha == self.gateway_sha
                && latest.agent_sha == self.agent_sha
        }) {
            self.retries.clone_from(&latest.retries);
            self.attempts.clone_from(&latest.attempts);
        }
        self
    }

    /// The nodes a deferred attempt still has to converge: its busy and held nodes, in canary order.
    fn pending(&self) -> Vec<String> {
        let Some(last) = self.attempts.last() else {
            return Vec::new();
        };
        self.nodes
            .iter()
            .filter(|node| last.nodes.contains_key(*node))
            .cloned()
            .collect()
    }

    fn fail(&mut self, status: Status, code: &str, message: &str) {
        self.status = status;
        self.finished_at = Some(Utc::now());
        self.error_code = Some(code.to_owned());
        self.message = Some(orbit_redact::redact_credentials(message));
    }

    fn is_busy_swap_deferred(&self) -> bool {
        self.status == Status::Deferred && self.attempts.last().is_some_and(is_busy_swap_attempt)
    }
}

/// Whether `attempt` failed purely because of a retryable busy swap (and any nodes held by it).
fn is_busy_swap_attempt(attempt: &Attempt) -> bool {
    attempt.error_code == BUSY_SWAP
        && attempt
            .nodes
            .values()
            .any(|node| retryable_swap(&node.error_code, node.busy_reason.as_deref()))
        && attempt.nodes.values().all(|node| {
            retryable_swap(&node.error_code, node.busy_reason.as_deref())
                || (node.error_code == CONVERGE_HELD && node.held_by.is_some())
        })
}

pub(super) async fn state() -> Result<State> {
    let row = db::sql(
        "SELECT last_rolled_out_gateway_sha, last_rolled_out_agent_sha, latest
                        FROM gateway_fleet_rollout WHERE id = 1",
    )?
    .select_one()
    .await?
    .ok_or_else(|| laravel::Error::msg("Gateway fleet rollout state is missing"))?;
    Ok(State {
        last_rolled_out_gateway_sha: row.try_get(0)?,
        last_rolled_out_agent_sha: row.try_get(1)?,
        latest: decode(row.try_get(2)?)?,
    })
}

async fn save(rollout: &Rollout) -> Result<()> {
    db::sql(
        "UPDATE gateway_fleet_rollout SET latest = ?1,
        last_rolled_out_gateway_sha = CASE WHEN ?2 THEN ?3 ELSE last_rolled_out_gateway_sha END,
        last_rolled_out_agent_sha = CASE WHEN ?2 THEN ?4 ELSE last_rolled_out_agent_sha END
        WHERE id = 1",
    )?
    .bind(serde_json::to_string(rollout).map_err(json_error)?)
    .bind(rollout.status == Status::Succeeded)
    .bind(&rollout.gateway_sha)
    .bind(&rollout.agent_sha)
    .update()
    .await?;
    if rollout.status == Status::Failed {
        super::pause_fleet(&rollout.gateway_sha, rollout.error_code.as_deref()).await?;
    }
    Ok(())
}

/// Reconcile a recorded Operation even when automation was disabled while it ran.
pub(super) async fn settle(fleet: &State) -> Result<Option<Work>> {
    let Some(mut rollout) = fleet
        .latest
        .clone()
        .filter(|rollout| rollout.status == Status::Running)
    else {
        return Ok(None);
    };
    let id = rollout
        .operation_id
        .ok_or_else(|| laravel::Error::msg("Fleet rollout has no Operation"))?;
    if let Some(operation) = db::get_operation(id).await? {
        if operation.status.is_open() {
            return Ok(Some(Work::WaitForFleet(id)));
        }
        if operation.status == db::Status::Succeeded {
            rollout.status = Status::Succeeded;
            rollout.retries.clear();
            rollout.next_retry_at = None;
        } else {
            settle_failure(&mut rollout, &operation);
        }
        rollout.finished_at = operation.finished_at;
    } else {
        rollout.fail(
            Status::Failed,
            "gateway.fleet_operation_missing",
            "The fleet converge Operation is missing.",
        );
    }
    db::transaction(async |_| save(&rollout).await).await?;
    Ok(Some(Work::Recheck))
}

/// Records a failed fleet converge:
/// - A retryable busy swap defers the target while each busy node has retries left for its cause.
/// - A failed fleet converge Operation (`Status::Failed`) retries up to 3 total consecutive attempts
///   on the same commit target with backoff (`60s` -> `5m`) before pausing `auto-release`.
/// - A cancelled Operation or an exhausted retry budget pauses with the genuine failure code,
///   never the code of a busy node beside it.
fn settle_failure(rollout: &mut Rollout, operation: &Operation) {
    let finished = operation.finished_at.unwrap_or_else(Utc::now);
    let message = operation
        .error
        .as_deref()
        .unwrap_or("Fleet convergence failed.");
    let outcome = classify(operation);
    // A replica transfer can still be the Operation's first failure alongside a genuine failure.
    let code = outcome
        .failure
        .as_deref()
        .or(operation.error_code.as_deref())
        .unwrap_or("gateway.fleet_rollout_failed");
    let busy = match &outcome.verdict {
        Verdict::Retry { busy } => Some(busy),
        Verdict::Fail => None,
    };
    let prior_failures = rollout
        .attempts
        .iter()
        .filter(|attempt| !is_busy_swap_attempt(attempt))
        .count();
    let record_attempt =
        busy.is_some() || operation.status == db::Status::Failed || !rollout.attempts.is_empty();
    if record_attempt {
        rollout.attempts.push(Attempt {
            operation_id: operation.id,
            finished_at: finished,
            error_code: if busy.is_some() { BUSY_SWAP } else { code }.to_owned(),
            nodes: outcome.nodes,
        });
    }
    rollout.next_retry_at = None;
    match busy {
        Some(busy) => match schedule(rollout, busy) {
            Some(at) => {
                rollout.fail(Status::Deferred, BUSY_SWAP, message);
                rollout.next_retry_at = Some(at);
            }
            // Out of retries: pause with the original busy code and every attempt.
            None => rollout.fail(Status::Failed, BUSY_SWAP, message),
        },
        None if operation.status == db::Status::Failed => {
            if let Some(&delay) = TRANSIENT_FAILURE_RETRY_DELAYS.get(prior_failures)
                && let Ok(delta) = TimeDelta::from_std(delay)
            {
                tracing::warn!(
                    gateway_sha = %rollout.gateway_sha,
                    agent_sha = ?rollout.agent_sha,
                    attempt = prior_failures + 1,
                    max_attempts = TRANSIENT_FAILURE_RETRY_DELAYS.len() + 1,
                    retry_in_secs = delay.as_secs(),
                    error_code = code,
                    "fleet rollout attempt failed; scheduling bounded retry before pausing"
                );
                rollout.fail(Status::Deferred, code, message);
                rollout.next_retry_at = Some(finished + delta);
            } else {
                rollout.fail(Status::Failed, code, message);
            }
        }
        None => rollout.fail(Status::Failed, code, message),
    }
}

/// What a failed fleet converge allows.
#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    /// Every failed node has a retryable busy swap or is held by such a node of the same
    /// Operation, and at least one is busy.
    Retry {
        busy: Vec<String>,
    },
    Fail,
}

#[derive(Debug)]
struct Classified {
    verdict: Verdict,
    nodes: BTreeMap<String, AttemptNode>,
    /// The code of the first node, in target order, that failed neither busy nor held.
    failure: Option<String>,
}

/// Reads only the structured per-node outcomes in the Operation's `result.nodes`: never its text,
/// its top-level code or a timestamp. A missing or unknown outcome fails.
fn classify(operation: &Operation) -> Classified {
    let mut nodes = BTreeMap::new();
    let fail = |nodes, failure| Classified {
        verdict: Verdict::Fail,
        nodes,
        failure,
    };
    let targets = operation.input["nodes"].as_array();
    let outcomes = operation
        .result
        .as_ref()
        .and_then(|result| result["nodes"].as_object());
    let (Some(targets), Some(outcomes), db::Status::Failed) = (targets, outcomes, operation.status)
    else {
        return fail(nodes, None);
    };
    let mut known = true;
    let mut failure = None;
    let mut busy = Vec::new();
    let mut held = Vec::new();
    for target in targets {
        let Some(name) = target.as_str() else {
            return fail(nodes, failure);
        };
        let Some(outcome) = outcomes.get(name) else {
            known = false;
            continue;
        };
        let text = |value: &Value| value.as_str().map(str::to_owned);
        let status = outcome["status"].as_str();
        if matches!(status, Some("unchanged" | "converged")) {
            continue;
        }
        let error_code = text(&outcome["error_code"]).unwrap_or_default();
        let busy_reason = text(&outcome["busy_reason"]);
        let held_by = text(&outcome["held_by"]["node"]);
        match status {
            Some("failed") if retryable_swap(&error_code, busy_reason.as_deref()) => {
                busy.push(name.to_owned());
            }
            Some("held") if error_code == CONVERGE_HELD => held.push((name, &outcome["held_by"])),
            _ => {
                known = false;
                if failure.is_none() && !error_code.is_empty() {
                    failure = Some(error_code.clone());
                }
            }
        }
        nodes.insert(
            name.to_owned(),
            AttemptNode {
                error_code,
                busy_reason,
                held_by,
            },
        );
    }
    // A hold counts only when it names a busy node of this same Operation and that node's cause.
    let caused_by_busy = |held_by: &Value| {
        held_by["node"].as_str().is_some_and(|node| {
            busy.iter().any(|b| b == node)
                && held_by["error_code"] == BUSY_SWAP
                && held_by["busy_reason"] == outcomes[node]["busy_reason"]
        })
    };
    if !known || busy.is_empty() || !held.iter().all(|(_, by)| caused_by_busy(by)) {
        return fail(nodes, failure);
    }
    Classified {
        verdict: Verdict::Retry { busy },
        nodes,
        failure: None,
    }
}

/// Recover each cause's budget from the stored attempts, keeping the public per-node totals.
/// A refused batch spends no retries, even if an operator later resumes the same target.
fn schedule(rollout: &mut Rollout, busy: &[String]) -> Option<DateTime<Utc>> {
    let (current, previous) = rollout.attempts.split_last()?;
    let mut used = BTreeMap::new();
    for attempt in previous
        .iter()
        .filter(|attempt| is_busy_swap_attempt(attempt))
    {
        let _ = take_retry(&mut used, attempt);
    }
    let wait = take_retry(&mut used, current)?;
    for node in busy {
        *rollout.retries.entry(node.clone()).or_default() += 1;
    }
    Some(current.finished_at + TimeDelta::from_std(wait).ok()?)
}

/// Take all busy nodes' next retries together and wait for the longest delay, or take none.
fn take_retry<'a>(
    used: &mut BTreeMap<(&'a str, &'a str), usize>,
    attempt: &'a Attempt,
) -> Option<Duration> {
    let busy = attempt
        .nodes
        .iter()
        .filter(|(_, node)| node.error_code == BUSY_SWAP)
        .filter_map(|(name, node)| Some((name.as_str(), node.busy_reason.as_deref()?)));
    let mut wait = Duration::ZERO;
    for (name, reason) in busy.clone() {
        let count = used.get(&(name, reason)).copied().unwrap_or(0);
        wait = wait.max(*swap_retry_delays(reason)?.get(count)?);
    }
    for key in busy {
        *used.entry(key).or_default() += 1;
    }
    Some(wait)
}

/// How long until `due`, or `None` once it has come.
fn until_due(due: DateTime<Utc>, now: DateTime<Utc>) -> Option<Duration> {
    (now < due).then(|| (due - now).to_std().unwrap_or_default())
}

/// Retries a deferred busy-swap attempt for the same target once it is due. `None` when there is
/// no such attempt, a newer target superseded it, or its pins or nodes changed: the caller then
/// starts a fresh attempt.
async fn retry(
    gateway: &AppState,
    fleet: &State,
    gateway_sha: &str,
    agent_sha: Option<&str>,
    gate: &Gate<'_>,
) -> Result<Option<Work>> {
    let Some(deferred) = fleet.latest.as_ref().filter(|latest| {
        latest.status == Status::Deferred
            && latest.gateway_sha == gateway_sha
            && latest.agent_sha.as_deref() == agent_sha
    }) else {
        return Ok(None);
    };
    if let Some(wait) = deferred
        .next_retry_at
        .and_then(|due| until_due(due, Utc::now()))
    {
        return Ok(Some(Work::RetryFleet(Instant::now() + wait)));
    }
    // A deferred non-busy transient failure retries via a fresh batch selection once its backoff is
    // due, preserving prior attempts via `Rollout::continuing`.
    if !deferred.is_busy_swap_deferred() {
        return Ok(None);
    }
    let attempt = deferred.attempts.len();
    let key = format!(
        "auto-release:{gateway_sha}:{}:retry-{attempt}",
        agent_sha.unwrap_or("none")
    );
    let mut rollout = deferred.clone();
    let result = api::transaction(async || {
        if !gate.open().await? {
            return Ok(Some(Work::Idle));
        }
        // Another pass may have admitted or replaced this attempt since the read.
        let current = state().await?.latest;
        if current.as_ref().is_none_or(|current| {
            current.status != Status::Deferred
                || current.attempts.len() != attempt
                || current.gateway_sha != gateway_sha
                || current.agent_sha.as_deref() != agent_sha
        }) {
            return Ok(Some(Work::Recheck));
        }
        rollout.status = Status::Running;
        rollout.started_at = Utc::now();
        rollout.finished_at = None;
        rollout.error_code = None;
        rollout.message = None;
        rollout.next_retry_at = None;
        if let Some(existing) = idb::find(RETRY_CALLER, RETRY_SCOPE, &key).await?
            && db::get_operation(existing.operation_id)
                .await?
                .is_some_and(|operation| operation.status.is_open())
        {
            // This attempt already has its Operation: follow it, never admit a second one. A
            // receipt whose Operation ended belongs to an earlier sequence and is replaced below.
            rollout.operation_id = Some(existing.operation_id);
            save(&rollout).await?;
            return Ok(Some(Work::WaitForFleet(existing.operation_id)));
        }
        let Some(targets) = retry_targets(gateway, deferred, agent_sha).await? else {
            return Ok(None);
        };
        // Automatic convergence is never full: each node reconciles only its drifted roles.
        let admitted = converge::admit_many(gateway, &targets, false).await?;
        idb::store(
            &idb::NewRecord {
                caller: RETRY_CALLER,
                scope: RETRY_SCOPE,
                key: &key,
                fingerprint: &key,
                secret_verifier: None,
                operation_id: admitted.operation.id,
            },
            Utc::now(),
        )
        .await?;
        // The rollout keeps every node of the target: those that converged in an earlier attempt stay covered
        // ([`State::covers`]), the retry admits only the waiting ones.
        rollout.operation_id = Some(admitted.operation.id);
        save(&rollout).await?;
        Ok(Some(Work::Fleet(admitted)))
    })
    .await;
    match result {
        Ok(work) => Ok(work),
        // A held target waits for its lock and keeps the attempt.
        Err(error) if error.code == "operation.target_busy" => {
            Ok(Some(Work::Busy(deferred.pending())))
        }
        Err(error) => {
            let mut rollout = deferred.clone();
            rollout.operation_id = None;
            rollout.next_retry_at = None;
            rollout.fail(Status::Failed, error.code, &error.message);
            db::transaction(async |_| {
                if gate.open().await? {
                    save(&rollout).await?;
                }
                Ok(())
            })
            .await?;
            Ok(Some(Work::Idle))
        }
    }
}

/// The deferred attempt's busy and held nodes, in canary order, when each is still an eligible
/// Linux node pinned to the target. `None` otherwise: a held node never goes without the busy
/// canary it waits for, so a changed node set or pin starts a fresh attempt instead. A node that
/// already runs the target stays: its converge finds nothing to swap.
async fn retry_targets(
    gateway: &AppState,
    deferred: &Rollout,
    agent_sha: Option<&str>,
) -> Result<Option<Vec<String>>> {
    let mut targets = Vec::new();
    for name in deferred.pending() {
        let Some(node) = db::get_node(&name).await? else {
            return Ok(None);
        };
        if !eligible(gateway, &node) || !converges(&node) {
            return Ok(None);
        }
        if let Some(sha) = agent_sha {
            let Some(tool) = tools::find(&name, tools::ORBIT_MANAGER, tools::AGENT_PACKAGE).await?
            else {
                return Ok(None);
            };
            if outdated(&tool, sha) {
                return Ok(None);
            }
        }
        targets.push(name);
    }
    Ok((!targets.is_empty()).then_some(targets))
}

/// During a deferred rollout, watch the same lock map Operations wake as they finish.
/// Only waits on synchronous node Claims or incompatible node lifecycle/role/converge Operations —
/// never stalls waiting for Shared readers to vanish so the rollout can enqueue in Hub FIFO behind them.
pub(super) async fn wait_until_available(gateway: &AppState, names: &[String]) -> Result<()> {
    let mut releases = gateway.locks.releases(None);
    loop {
        let mut busy = false;
        for name in names {
            if gateway.locks.has_node_claim(name) || db::has_running_node_operation(name).await? {
                busy = true;
                break;
            }
        }
        if !busy || !releases.next().await {
            return Ok(());
        }
    }
}

/// Waits without polling for a deferred macOS rollout: wakes as soon as any exclusive or non-FIFO
/// blocking lock or active CI/signing/Polar/update operation clears on `nodes`, or any tracked
/// macOS node changes presence/heartbeat posture. Shared Hub FIFO work does not hold back waking.
pub(super) async fn wait_until_macos_ready(
    gateway: &AppState,
    nodes: &[String],
    initial_presence: &[(String, NodePresenceSnapshot)],
) -> Result<()> {
    let mut releases = gateway.locks.releases(None);
    let mut presence_changes = gateway.presence.changes();
    loop {
        if initial_presence
            .iter()
            .any(|(name, snap)| snapshot_node_presence(gateway, name) != *snap)
        {
            return Ok(());
        }
        let mut any_busy = false;
        for name in nodes {
            if macos_node_busy_with(
                gateway,
                name,
                NodeLockCheck::Include,
                None,
                MacosBusyScope::ExclusiveOnly,
            )
            .await?
            {
                any_busy = true;
                break;
            }
        }
        if !any_busy && !nodes.is_empty() {
            return Ok(());
        }
        tokio::select! {
            released = releases.next() => {
                if !released {
                    return Ok(());
                }
            }
            changed = presence_changes.changed() => {
                if changed.is_err() {
                    return Ok(());
                }
            }
        }
    }
}

fn eq_hex_digest(actual: &str, expected: &str) -> bool {
    let actual_lower = actual.to_ascii_lowercase();
    let expected_lower = expected.to_ascii_lowercase();
    Sha256Hex::parse(&actual_lower).is_some()
        && Sha256Hex::parse(&expected_lower).is_some()
        && constant_time_eq(actual_lower.as_bytes(), expected_lower.as_bytes())
}

fn is_interrupted_or_transient_tool_error(code: Option<&str>) -> bool {
    matches!(
        code,
        Some(
            "operation.interrupted"
                | "tool.node_offline"
                | "tool.agent_swap_unconfirmed"
                | "tool.agent_update_busy"
        )
    )
}

fn is_darwin_not_ready_retryable(error: &ApiError) -> Option<bool> {
    if error.code != DARWIN_ASSET_NOT_READY {
        return None;
    }
    Some(
        error.body()["error"]["details"]["retryable"]
            .as_bool()
            .unwrap_or(false),
    )
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum NodeLockCheck {
    Include,
    AlreadyHeld,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MacosBusyScope {
    /// Any exclusive/non-FIFO blocker or open non-Polar operation (health and app-delivery checks).
    AnyOpen,
    /// Only exclusive or non-FIFO blockers; Shared Hub FIFO work may be queued behind instead.
    ExclusiveOnly,
}

/// Returns `true` when `node` currently has an exclusive node/tool lock or operation, swap, CI
/// Scale Set job, macOS signing run, actively locked iOS delivery dispatch, or other open
/// operation targeting `node`.
///
/// Open `macos.ios_delivery` Operations intentionally release `delivery_lock_key()` and
/// `delivery_node_lock_key()` between retries/phases so the delivery host can update `orbit-agent`
/// without deadlock; therefore `macos.ios_delivery` blocks only while its active dispatch locks
/// are held.
pub(crate) async fn macos_node_busy(
    gateway: &AppState,
    node: &str,
    lock_check: NodeLockCheck,
) -> Result<bool> {
    macos_node_busy_with(gateway, node, lock_check, None, MacosBusyScope::AnyOpen).await
}

async fn macos_node_busy_with(
    gateway: &AppState,
    node: &str,
    lock_check: NodeLockCheck,
    except_op: Option<Uuid>,
    scope: MacosBusyScope,
) -> Result<bool> {
    if (lock_check == NodeLockCheck::Include && gateway.locks.has_exclusive_node(node, except_op))
        || gateway
            .locks
            .held(&Key::new(ResourceKind::MacosSigning, node))
        || gateway
            .locks
            .held(&Key::new(ResourceKind::CiScaleSet, format!("node:{node}")))
    {
        return Ok(true);
    }
    if gateway
        .presence
        .online_agent(node)
        .and_then(|hb| hb.install)
        .is_some_and(|install| install.outcome == InstallOutcome::Swapping)
    {
        return Ok(true);
    }
    for (_, op) in db::open_operations_ordered().await? {
        if Some(op.id) == except_op || op.kind == operations::kinds::MACOS_IOS_DELIVERY {
            continue;
        }
        match operations::node_ownership(&op) {
            Some((crate::locks::Mode::Exclusive, nodes))
                if nodes.iter().any(|target| target == node) =>
            {
                return Ok(true);
            }
            Some((crate::locks::Mode::Shared, nodes))
                if scope == MacosBusyScope::AnyOpen
                    && nodes.iter().any(|target| target == node) =>
            {
                return Ok(true);
            }
            Some(_) => {}
            None if op.node == node => return Ok(true),
            None => {}
        }
    }
    let active_ci_assignment: Option<i64> = db::sql(
        "SELECT 1
         FROM ci_scaleset_macos_assignments
         WHERE node = ?1
           AND phase NOT IN ('cleaned', 'quarantined')
         LIMIT 1",
    )?
    .bind(node)
    .scalar()
    .await?;
    if active_ci_assignment.is_some() {
        return Ok(true);
    }
    let active_ci_set: Option<i64> = db::sql(
        "SELECT 1
         FROM ci_scaleset_macos_sets
         WHERE node = ?1
           AND phase NOT IN ('cleaned', 'quarantined')
         LIMIT 1",
    )?
    .bind(node)
    .scalar()
    .await?;
    Ok(active_ci_set.is_some())
}

pub(crate) fn macos_node_priority<'a>(
    name: &'a str,
    canary_nodes: &[String],
    signing_node: Option<&str>,
) -> (u8, &'a str) {
    if canary_nodes.iter().any(|c| c == name) {
        (0, name)
    } else if signing_node == Some(name) {
        (2, name)
    } else {
        (1, name)
    }
}

/// Returns `true` when `node` has a durable, succeeded fixed-path migration completion record in
/// `activities` backed by a settled `Status::Succeeded` Operation.
pub(super) async fn has_completed_fixed_path_migration(node: &str) -> Result<bool> {
    let found: Option<i64> = db::sql(
        "SELECT 1
         FROM activities a
         JOIN operations o ON o.id = a.operation_id
         WHERE a.command = ?1
           AND a.target_type = 'macos_agent_migration'
           AND a.target_node = ?2
           AND json_extract(a.properties, '$.outcome') = 'migrated'
           AND o.status = 'succeeded'
         LIMIT 1",
    )?
    .bind(MACOS_FIXED_PATH_AUDIT_COMMAND)
    .bind(node)
    .scalar()
    .await?;
    Ok(found.is_some())
}

async fn has_migrated_audit(node: &str, sha: &str, op_id: Uuid) -> Result<bool> {
    let found: Option<i64> = db::sql(
        "SELECT 1
         FROM activities
         WHERE command = ?1
           AND target_type = 'macos_agent_migration'
           AND target_node = ?2
           AND target_id = ?3
           AND operation_id = ?4
           AND json_extract(properties, '$.outcome') = 'migrated'
         LIMIT 1",
    )?
    .bind(MACOS_FIXED_PATH_AUDIT_COMMAND)
    .bind(node)
    .bind(format!("{node}:{sha}"))
    .bind(op_id.to_string())
    .scalar()
    .await?;
    Ok(found.is_some())
}

async fn record_migrated_audit_if_new(
    node: &str,
    sha: &str,
    operation_id: Uuid,
    properties: Value,
) -> Result<()> {
    if has_migrated_audit(node, sha, operation_id).await? {
        return Ok(());
    }
    activities::insert(&NewActivity {
        request_id: Uuid::new_v4().to_string(),
        command: MACOS_FIXED_PATH_AUDIT_COMMAND.into(),
        method: "SYSTEM".into(),
        path: MIGRATION_AUDIT_PATH.into(),
        status: "succeeded",
        http_status: Some(200),
        error_code: None,
        message: Some("macOS agent fixed-path migration confirmed".into()),
        caller_node: None,
        caller_ip: None,
        target_node: Some(node.to_owned()),
        target_type: Some("macos_agent_migration".into()),
        target_id: Some(format!("{node}:{sha}")),
        operation_id: Some(operation_id.to_string()),
        duration_ms: 0,
        properties,
        created_at: Utc::now(),
    })
    .await?;
    Ok(())
}

/// Loads `tool.update` operations for one macOS node's core `orbit-agent` Tool targeting `sha`,
/// ordered oldest-first by insertion sequence.
async fn load_macos_target_ops(node: &str, sha: &str) -> Result<Vec<Operation>> {
    let rows = db::sql(
        "SELECT id
         FROM operations
         WHERE node = ?1
           AND kind = ?2
           AND json_extract(params, '$.manager') IN (?3, ?4)
           AND json_extract(params, '$.package') = ?5
           AND json_extract(params, '$.desired_version') = ?6
         ORDER BY rowid ASC",
    )?
    .bind(node)
    .bind(operations::tools::UPDATE)
    .bind(tools::AGENT_MANAGER)
    .bind(tools::ORBIT_MANAGER)
    .bind(tools::AGENT_PACKAGE)
    .bind(sha)
    .select()
    .await?;

    let mut ops = Vec::with_capacity(rows.len());
    for row in rows {
        let raw_id: String = row.try_get(0)?;
        let Ok(id) = Uuid::parse_str(&raw_id) else {
            continue;
        };
        if let Some(op) = db::get_operation(id).await? {
            ops.push(op);
        }
    }
    Ok(ops)
}

/// Returns `true` when `op` was dispatched from an already-confirmed signed intent for the exact
/// same `(sha, tarball_sha256, binary_sha256)` — i.e., a confirmed Pass 2 update.
fn is_confirmed_same_sha_pin(
    op: &Operation,
    sha: &str,
    tarball_sha256: &str,
    binary_sha256: &str,
) -> bool {
    let Some(prev) = op.input.get("previous") else {
        return false;
    };
    prev.get("desired_version").and_then(Value::as_str) == Some(sha)
        && prev.get("installed_version").and_then(Value::as_str) == Some(sha)
        && prev
            .get("release")
            .and_then(|v| v.get("sha256"))
            .and_then(Value::as_str)
            .is_some_and(|prev_sha| eq_hex_digest(prev_sha, tarball_sha256))
        && prev
            .get("binary_sha256")
            .and_then(Value::as_str)
            .is_some_and(|prev_bin| eq_hex_digest(prev_bin, binary_sha256))
}

fn op_confirms_signed_binary(
    op: &Operation,
    sha: &str,
    tarball_sha256: &str,
    binary_sha256: &str,
) -> bool {
    if op.status != db::Status::Succeeded || eq_hex_digest(binary_sha256, tarball_sha256) {
        return false;
    }
    let Some(res) = op.result.as_ref() else {
        return false;
    };
    res.get("installed_version").and_then(Value::as_str) == Some(sha)
        && res
            .get("source_sha256")
            .and_then(Value::as_str)
            .is_some_and(|actual| eq_hex_digest(actual, tarball_sha256))
        && res
            .get("binary_sha256")
            .and_then(Value::as_str)
            .is_some_and(|actual| eq_hex_digest(actual, binary_sha256))
}

fn op_outcome(op: &Operation) -> Option<&str> {
    op.result
        .as_ref()
        .and_then(|res| res.get("outcome"))
        .and_then(Value::as_str)
}

/// Settles fixed-path migration when a capable signed agent completes a same-SHA same-pin second
/// confirmed `tool.update` with verified actual signed `binary_sha256` and `applied` or
/// `unchanged` outcome (on a capable agent, `unchanged` is only returned from verified live path).
///
/// Only called after [`MigrationEligibility::Eligible`] is proven for `sha`.
async fn try_settle_pass2_migration(
    node: &str,
    sha: &str,
    tarball_sha256: &str,
    binary_sha256: &str,
    ops: &[Operation],
) -> Result<bool> {
    let Some(pass2_op) = ops.iter().rev().find(|op| {
        is_confirmed_same_sha_pin(op, sha, tarball_sha256, binary_sha256)
            && op_confirms_signed_binary(op, sha, tarball_sha256, binary_sha256)
            && matches!(op_outcome(op), Some("applied" | "unchanged"))
    }) else {
        return Ok(false);
    };

    record_migrated_audit_if_new(
        node,
        sha,
        pass2_op.id,
        json!({
            "outcome": "migrated",
            "node": node,
            "source_commit": sha,
            "tarball_sha256": tarball_sha256,
            "binary_sha256": binary_sha256,
            "pass2_operation_id": pass2_op.id.to_string(),
            "pass2_outcome": op_outcome(pass2_op),
        }),
    )
    .await?;
    Ok(true)
}

/// Checks whether `node` is online, idle, not swapping, and both its live heartbeat and converged
/// managed `orbit-agent` Tool confirm `(sha, tarball_sha256, binary_sha256)`.
async fn macos_node_healthy_on(
    gateway: &AppState,
    node_name: &str,
    sha: &str,
    tarball_sha256: &str,
    binary_sha256: &str,
) -> Result<bool> {
    if eq_hex_digest(binary_sha256, tarball_sha256) {
        return Ok(false);
    }
    let Some(node) = db::get_node(node_name).await? else {
        return Ok(false);
    };
    if node.platform != "macos" || !node.agent || node.seal_key.is_none() {
        return Ok(false);
    }
    let Some(hb) = gateway.presence.online_agent(node_name) else {
        return Ok(false);
    };
    if hb
        .install
        .as_ref()
        .is_some_and(|install| install.outcome == InstallOutcome::Swapping)
    {
        return Ok(false);
    }
    if hb.runtime_version.as_deref() != Some(sha)
        || !hb
            .sha256
            .as_deref()
            .is_some_and(|actual| eq_hex_digest(actual, binary_sha256))
    {
        return Ok(false);
    }
    let Some(tool) = tools::find(node_name, tools::ORBIT_MANAGER, tools::AGENT_PACKAGE).await?
    else {
        return Ok(false);
    };
    if tool.status != "installed"
        || tool.desired_version.as_deref() != Some(sha)
        || tool.installed_version.as_deref() != Some(sha)
        || !tool
            .release
            .as_ref()
            .is_some_and(|release| eq_hex_digest(&release.sha256, tarball_sha256))
        || !tool
            .confirmed_agent_binary()
            .is_some_and(|confirmed| eq_hex_digest(confirmed, binary_sha256))
    {
        return Ok(false);
    }
    if macos_node_busy(gateway, node_name, NodeLockCheck::Include).await? {
        return Ok(false);
    }
    Ok(true)
}

enum RetryVerdict {
    Allow,
    Busy,
    CoolingDown(Instant),
    Halted,
}

/// Evaluates ONE shared retry budget and cooldown across all `tool.update` attempts for
/// `(node, sha)` (Pass 1 and Pass 2 combined).
fn evaluate_node_sha_retry(ops: &[Operation]) -> RetryVerdict {
    if ops.iter().any(|op| op.status.is_open()) {
        return RetryVerdict::Busy;
    }
    let Some(last) = ops.last() else {
        return RetryVerdict::Allow;
    };
    match last.status {
        db::Status::Queued | db::Status::Running => RetryVerdict::Busy,
        db::Status::Succeeded => RetryVerdict::Allow,
        db::Status::Cancelled => RetryVerdict::Halted,
        db::Status::Failed => {
            if !is_interrupted_or_transient_tool_error(last.error_code.as_deref()) {
                return RetryVerdict::Halted;
            }
            // A busy helper defers cleanly: it waits out the cooldown but never spends the
            // budget, so a node kept busy by other work is never reported as a terminal failure.
            let retryable_failures = ops
                .iter()
                .filter(|op| {
                    op.status == db::Status::Failed
                        && op.error_code.as_deref() != Some(BUSY_SWAP)
                        && is_interrupted_or_transient_tool_error(op.error_code.as_deref())
                })
                .count();
            if retryable_failures >= MAX_INTERRUPTED_MACOS_RETRIES {
                return RetryVerdict::Halted;
            }
            let finished = last.finished_at.unwrap_or(last.created_at);
            let retry_at = finished
                + TimeDelta::from_std(MACOS_RETRY_COOLDOWN)
                    .unwrap_or_else(|_| TimeDelta::seconds(5));
            let now = Utc::now();
            if now < retry_at {
                let remaining = (retry_at - now)
                    .to_std()
                    .unwrap_or(Duration::from_millis(50));
                return RetryVerdict::CoolingDown(Instant::now() + remaining);
            }
            RetryVerdict::Allow
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum MacosNodeAction {
    UpToDate,
    Busy,
    RetryAfter(Instant),
    WaitForPresence,
    DeferredPreMigration,
    Halted,
    DispatchUpdate { pass2: bool },
}

async fn plan_macos_node_action(
    gateway: &AppState,
    tool: &Tool,
    sha: &str,
    tarball_sha256: &str,
    binary_sha256: &str,
    migration_eligibility: MigrationEligibility,
) -> Result<MacosNodeAction> {
    if macos_node_busy_with(
        gateway,
        &tool.node,
        NodeLockCheck::Include,
        None,
        MacosBusyScope::ExclusiveOnly,
    )
    .await?
        || matches!(tool.status.as_str(), "updating" | "installing")
    {
        return Ok(MacosNodeAction::Busy);
    }

    let ops = load_macos_target_ops(&tool.node, sha).await?;
    let mut migrated = has_completed_fixed_path_migration(&tool.node).await?;

    if !migrated {
        match migration_eligibility {
            MigrationEligibility::Ineligible => return Ok(MacosNodeAction::DeferredPreMigration),
            MigrationEligibility::RetryableError => {
                return Ok(MacosNodeAction::RetryAfter(
                    Instant::now() + MIGRATION_CHECK_RETRY_COOLDOWN,
                ));
            }
            MigrationEligibility::Eligible => {}
        }

        if try_settle_pass2_migration(&tool.node, sha, tarball_sha256, binary_sha256, &ops).await? {
            migrated = true;
        }
    }

    if migrated
        && macos_node_healthy_on(gateway, &tool.node, sha, tarball_sha256, binary_sha256).await?
    {
        return Ok(MacosNodeAction::UpToDate);
    }

    match evaluate_node_sha_retry(&ops) {
        RetryVerdict::Busy => return Ok(MacosNodeAction::Busy),
        RetryVerdict::CoolingDown(deadline) => return Ok(MacosNodeAction::RetryAfter(deadline)),
        RetryVerdict::Halted => return Ok(MacosNodeAction::Halted),
        RetryVerdict::Allow => {}
    }

    if tool.status == "failed"
        && tool.desired_version.as_deref() == Some(sha)
        && tool
            .release
            .as_ref()
            .is_some_and(|r| eq_hex_digest(&r.sha256, tarball_sha256))
        && !is_interrupted_or_transient_tool_error(tool.error_code.as_deref())
    {
        return Ok(MacosNodeAction::Halted);
    }

    if migrated {
        if tool.status == "installed"
            && tool.desired_version.as_deref() == Some(sha)
            && tool.installed_version.as_deref() == Some(sha)
            && tool
                .release
                .as_ref()
                .is_some_and(|r| eq_hex_digest(&r.sha256, tarball_sha256))
            && tool
                .confirmed_agent_binary()
                .is_some_and(|b| eq_hex_digest(b, binary_sha256))
        {
            return Ok(MacosNodeAction::WaitForPresence);
        }
        return Ok(MacosNodeAction::DispatchUpdate { pass2: false });
    }

    // Unmigrated node with proven eligible commit: check whether Pass 1 has terminally settled.
    let pass1_succeeded = ops.iter().rev().find(|op| {
        !is_confirmed_same_sha_pin(op, sha, tarball_sha256, binary_sha256)
            && op_confirms_signed_binary(op, sha, tarball_sha256, binary_sha256)
    });

    if let Some(pass1_op) = pass1_succeeded {
        if pass1_op.finished_at.is_none() {
            return Ok(MacosNodeAction::Busy);
        }
        let tool_ready_for_pass2 = tool.desired_version.as_deref() == Some(sha)
            && tool
                .release
                .as_ref()
                .is_some_and(|r| eq_hex_digest(&r.sha256, tarball_sha256))
            && tool
                .confirmed_agent_binary()
                .is_some_and(|b| eq_hex_digest(b, binary_sha256))
            && (tool.status == "installed"
                || (tool.status == "failed"
                    && is_interrupted_or_transient_tool_error(tool.error_code.as_deref())));
        if !tool_ready_for_pass2 {
            return Ok(MacosNodeAction::WaitForPresence);
        }
        let Some(hb) = gateway.presence.online_agent(&tool.node) else {
            return Ok(MacosNodeAction::WaitForPresence);
        };
        let install_terminal = hb.install.as_ref().is_none_or(|install| {
            install.outcome != InstallOutcome::Swapping
                && (install.version != sha || install.outcome == InstallOutcome::Installed)
        });
        if hb.runtime_version.as_deref() != Some(sha)
            || !hb
                .sha256
                .as_deref()
                .is_some_and(|actual| eq_hex_digest(actual, binary_sha256))
            || !install_terminal
        {
            return Ok(MacosNodeAction::WaitForPresence);
        }
        return Ok(MacosNodeAction::DispatchUpdate { pass2: true });
    }

    Ok(MacosNodeAction::DispatchUpdate { pass2: false })
}

/// The error code of the terminal `tool.update` failure that halted `agent` at `sha`.
async fn halted_error_code(agent: &Tool, sha: &str) -> Result<String> {
    let ops = load_macos_target_ops(&agent.node, sha).await?;
    let code = match ops.last() {
        Some(op) if op.status == db::Status::Cancelled => Some("operation.cancelled".to_owned()),
        Some(op) if op.status == db::Status::Failed => op.error_code.clone(),
        _ => None,
    };
    Ok(code
        .or_else(|| agent.error_code.clone())
        .unwrap_or_else(|| MAC_INSTALL_FAILED.to_owned()))
}

/// Fallback pause code when a halted macOS install recorded no error code.
const MAC_INSTALL_FAILED: &str = "tool.agent_install_failed";

/// Online Linux and macOS nodes with a managed agent take part in a rollout.
pub(super) fn eligible(gateway: &AppState, node: &db::Node) -> bool {
    node.agent
        && Platform::for_node(&node.platform).is_some()
        && gateway.presence.is_online(&node.name)
}

/// Only Linux nodes run `node.converge`. A macOS node takes a new agent through `tool.update`.
pub(super) fn converges(node: &db::Node) -> bool {
    Platform::for_node(&node.platform) == Some(Platform::LinuxX86_64)
}

fn risk(node: &db::Node, serving_node: Option<&str>) -> u8 {
    if serving_node == Some(node.name.as_str()) {
        return u8::MAX;
    }
    node.roles
        .iter()
        .map(|role| match role.role.as_str() {
            "ingress" => 4,
            "app-prod" => 3,
            "database" | "websocket" | "vpn" | "dns" | "nats" => 2,
            "app-dev" => 0,
            _ => 1,
        })
        .max()
        .unwrap_or(0)
}

struct Batch {
    /// Linux nodes for the fleet converge.
    nodes: Vec<String>,
    /// Linux agent Tools the converge pins to the new commit.
    repin: Vec<Tool>,
    /// macOS agent Tools that each take the new commit through their own `tool.update`.
    macos: Vec<Tool>,
    behind: bool,
}

/// Linux nodes currently streaming as the source of an open enabled `instance.replica` Operation.
///
/// Deprioritized behind idle peers within the same canary risk tier so a replica transfer on one
/// `app-dev` node (e.g. `beast`) does not select that node as the canary and hold the rest of the
/// fleet behind `tool.agent_update_busy`.
async fn active_replica_source_nodes() -> Result<HashSet<String>> {
    let rows = db::sql(
        "SELECT DISTINCT json_extract(params, '$.source')
         FROM operations
         WHERE kind = ?1
           AND status IN ('queued', 'running')
           AND json_extract(params, '$.enabled') = 1
           AND json_extract(params, '$.source') IS NOT NULL",
    )?
    .bind(orbit_proto::action::INSTANCE_REPLICA)
    .select()
    .await?;
    let mut sources = HashSet::with_capacity(rows.len());
    for row in rows {
        if let Ok(Some(node)) = row.try_get::<Option<String>>(0) {
            sources.insert(node);
        }
    }
    Ok(sources)
}

impl Batch {
    /// Linux agents are compared with `linux_sha` and macOS agents with `darwin_sha`: under a
    /// promotion each platform has its own promoted entry and commit.
    async fn select(
        gateway: &AppState,
        linux_sha: Option<&str>,
        darwin_sha: Option<&str>,
    ) -> Result<Self> {
        let mut nodes = db::list_nodes(None, i64::MAX as usize).await?;
        nodes.retain(|node| eligible(gateway, node));
        let busy_replica_sources = active_replica_source_nodes().await?;
        let serving = gateway.serving_node.as_deref();
        nodes.sort_by(|a, b| {
            risk(a, serving)
                .cmp(&risk(b, serving))
                .then_with(|| {
                    busy_replica_sources
                        .contains(&a.name)
                        .cmp(&busy_replica_sources.contains(&b.name))
                })
                .then_with(|| a.name.cmp(&b.name))
        });
        let mut batch = Self {
            nodes: Vec::with_capacity(nodes.len()),
            repin: Vec::new(),
            macos: Vec::new(),
            behind: false,
        };
        for node in nodes {
            let linux = converges(&node);
            let target = if linux { linux_sha } else { darwin_sha };
            if let Some(sha) = target
                && let Some(tool) =
                    tools::find(&node.name, tools::ORBIT_MANAGER, tools::AGENT_PACKAGE).await?
            {
                if !linux {
                    if !macos_tool_settled_and_migrated(gateway, &tool, sha).await? {
                        batch.macos.push(tool);
                    }
                    continue;
                }
                if !outdated(&tool, sha) {
                    let heartbeat = gateway.presence.online_agent(&node.name);
                    let running = heartbeat
                        .as_ref()
                        .and_then(|hb| hb.runtime_version.as_deref())
                        .or(tool.installed_version.as_deref());
                    batch.behind |= running != Some(sha);
                } else {
                    batch.repin.push(tool);
                }
            }
            if linux {
                batch.nodes.push(node.name);
            }
        }
        let canary_nodes = configured_canary_mac_nodes();
        let signing_node = orbit_gateway_core::macos_signing::signing_node_hint(gateway);
        batch.macos.sort_by(|a, b| {
            macos_node_priority(&a.node, &canary_nodes, signing_node.as_deref()).cmp(
                &macos_node_priority(&b.node, &canary_nodes, signing_node.as_deref()),
            )
        });
        Ok(batch)
    }

    /// Whether the fleet takes a converge: a new Gateway or agent target, an agent behind or to repin, or a node the
    /// last converge for this target did not reach (`uncovered`). None of these makes it full: each node plans from
    /// its own report and an in-sync role gets no order.
    fn needs_rollout(&self, gateway_changed: bool, agent_changed: bool, uncovered: bool) -> bool {
        !self.nodes.is_empty()
            && (gateway_changed
                || agent_changed
                || uncovered
                || self.behind
                || !self.repin.is_empty())
    }
}

async fn macos_tool_settled_and_migrated(
    gateway: &AppState,
    tool: &Tool,
    sha: &str,
) -> Result<bool> {
    if tool.status != "installed"
        || tool.desired_version.as_deref() != Some(sha)
        || tool.installed_version.as_deref() != Some(sha)
        || tool.release.is_none()
    {
        return Ok(false);
    }
    let Some(confirmed_binary) = tool.confirmed_agent_binary() else {
        return Ok(false);
    };
    let Some(hb) = gateway.presence.online_agent(&tool.node) else {
        return Ok(false);
    };
    if hb.runtime_version.as_deref() != Some(sha)
        || !hb
            .sha256
            .as_deref()
            .is_some_and(|actual| eq_hex_digest(actual, confirmed_binary))
        || hb
            .install
            .as_ref()
            .is_some_and(|install| install.outcome == InstallOutcome::Swapping)
    {
        return Ok(false);
    }
    has_completed_fixed_path_migration(&tool.node).await
}

fn outdated(tool: &Tool, sha: &str) -> bool {
    tool.desired_version.as_deref() != Some(sha) || tool.release.is_none()
}

/// Starts a `tool.update` for eligible macOS agents using verified retained signed pins only.
///
/// Enforces:
/// - No version suffix and no unsigned fallback. Before the first promotion, a missing build skips
///   macOS and `DARWIN_ASSET_NOT_READY` defers Darwin only without pausing Linux; under a promotion
///   [`roll_out`] has already resolved and bound `pin` to the promoted entry, or blocked both
///   platforms, before this runs.
/// - First install on unmigrated Macs requires a proven migration-capable commit
///   (`migration_eligibility`).
/// - Sequences `nick` healthy, confirmed, and migrated strictly before `mini`.
/// - Refuses swaps during active CI, signing, Polar, or other release work.
/// - Runs a second idempotent same signed SHA+pin `tool.update` after Pass 1 settles to move from
///   the legacy `13e0444d` versioned layout to the fixed live path, then upgrades directly thereafter.
async fn update_macos<M, MF, B, BF>(
    gateway: &AppState,
    gate: &Gate<'_>,
    sha: &str,
    agents: &[Tool],
    pin: ApiResult<ResolvedPin>,
    mut migration_eligibility: M,
    mut app_bundle_eligibility: B,
) -> Result<MacosWait>
where
    M: FnMut(String) -> MF + Send,
    MF: Future<Output = Result<MigrationEligibility>> + Send,
    B: FnMut(String) -> BF + Send,
    BF: Future<Output = Result<MigrationEligibility>> + Send,
{
    if !is_valid_source_commit(sha) {
        tracing::warn!(%sha, "refusing macOS agent rollout with non-40-hex commit version");
        return Ok(MacosWait::Idle);
    }
    let pin = match pin {
        Ok(pin) => pin,
        Err(error) if error.code == "gateway.agent_asset_missing" => {
            tracing::info!(%sha, "no macOS agent build for this commit; macOS agents keep their pin");
            return Ok(MacosWait::Idle);
        }
        Err(error) if is_darwin_not_ready_retryable(&error) == Some(true) => {
            tracing::info!(
                %sha,
                code = error.code,
                "signed macOS agent build is not ready yet; deferring Darwin only without pausing Linux"
            );
            return Ok(MacosWait::DeferredRetryable);
        }
        Err(error) if is_darwin_not_ready_retryable(&error) == Some(false) => {
            tracing::warn!(
                %sha,
                code = error.code,
                "retained signed macOS agent build failed verification (non-retryable); deferring Darwin only"
            );
            return Ok(MacosWait::Idle);
        }
        Err(error) => {
            tracing::warn!(%sha, code = error.code, "macOS agent pin unavailable");
            return Ok(MacosWait::Idle);
        }
    };

    let Some(expected_binary_sha256) = pin.binary_sha256.as_deref().filter(|digest| {
        let lower = digest.to_ascii_lowercase();
        Sha256Hex::parse(&lower).is_some() && !eq_hex_digest(digest, &pin.release.sha256)
    }) else {
        tracing::warn!(
            %sha,
            "refusing macOS agent rollout without a verified executable SHA-256 distinct from tarball digest"
        );
        return Ok(MacosWait::Idle);
    };

    let canary_nodes = configured_canary_mac_nodes();
    let signing_node = orbit_gateway_core::macos_signing::signing_node_hint(gateway);
    let mut registered_canaries: Vec<String> = Vec::new();
    for canary in &canary_nodes {
        if signing_node.as_deref() == Some(canary.as_str()) {
            continue;
        }
        if db::get_node(canary)
            .await?
            .is_some_and(|node| node.platform == "macos" && node.agent)
        {
            registered_canaries.push(canary.clone());
        }
    }

    let mut cached_migration_eligibility: Option<MigrationEligibility> = None;
    let mut cached_app_bundle_eligibility: BTreeMap<String, MigrationEligibility> = BTreeMap::new();
    let mut busy_nodes: Vec<String> = Vec::new();
    let mut watch_presence: Vec<(String, NodePresenceSnapshot)> = Vec::new();
    let mut earliest_deadline: Option<Instant> = None;
    let mut record_presence = |name: &str| {
        if !watch_presence.iter().any(|(existing, _)| existing == name) {
            watch_presence.push((name.to_owned(), snapshot_node_presence(gateway, name)));
        }
    };

    for agent in agents {
        if signing_node.as_deref() == Some(agent.node.as_str()) && !registered_canaries.is_empty() {
            let mut deferred_by_canary = false;
            for canary in &registered_canaries {
                let canary_ready = macos_node_healthy_on(
                    gateway,
                    canary,
                    sha,
                    &pin.release.sha256,
                    expected_binary_sha256,
                )
                .await?
                    && has_completed_fixed_path_migration(canary).await?;
                if !canary_ready {
                    tracing::info!(
                        %sha,
                        signing_node = %agent.node,
                        canary = %canary,
                        "deferring signing node Technician update until configured canary is healthy, confirmed, and migrated"
                    );
                    if macos_node_busy(gateway, canary, NodeLockCheck::Include).await?
                        && !busy_nodes.iter().any(|n| n == canary)
                    {
                        busy_nodes.push(canary.clone());
                    }
                    record_presence(canary);
                    deferred_by_canary = true;
                }
            }
            if deferred_by_canary {
                continue;
            }
        }

        // Zero-breakage gate: delivering an `Orbit Agent.app` `.zip` bundle to any macOS node
        // requires proving that the target Mac's currently running `orbit-agent` equals
        // `DARWIN_APP_BUNDLE_CAPABLE_COMMIT` or is a proven descendant on protected
        // `refs/heads/main`. Pre-`858c6883` agents cannot unpack `.zip` bundles and are refused
        // cleanly without pausing Linux rollouts.
        if pin.is_app_bundle() {
            let running_sha = gateway
                .presence
                .online_agent(&agent.node)
                .and_then(|hb| hb.runtime_version)
                .filter(|v| is_valid_source_commit(v));
            let bundle_eligibility = match running_sha.as_deref() {
                None => MigrationEligibility::Ineligible,
                Some(running) if running == TRUSTED_BASELINE_SIGNER_COMMIT => {
                    MigrationEligibility::Ineligible
                }
                Some(running) if running == DARWIN_APP_BUNDLE_CAPABLE_COMMIT => {
                    MigrationEligibility::Eligible
                }
                Some(running) => {
                    if let Some(&cached) = cached_app_bundle_eligibility.get(running) {
                        cached
                    } else {
                        let checked = app_bundle_eligibility(running.to_owned()).await?;
                        cached_app_bundle_eligibility.insert(running.to_owned(), checked);
                        checked
                    }
                }
            };
            match bundle_eligibility {
                MigrationEligibility::Eligible => {}
                MigrationEligibility::RetryableError => {
                    let deadline = Instant::now() + MIGRATION_CHECK_RETRY_COOLDOWN;
                    earliest_deadline = Some(match earliest_deadline {
                        Some(existing) => existing.min(deadline),
                        None => deadline,
                    });
                    record_presence(&agent.node);
                    continue;
                }
                MigrationEligibility::Ineligible => {
                    tracing::error!(
                        node = %agent.node,
                        target_sha = %sha,
                        running_sha = ?running_sha,
                        required_base = DARWIN_APP_BUNDLE_CAPABLE_COMMIT,
                        "refusing to deliver Orbit Agent.app (.zip) to macOS node: currently running orbit-agent is not proven at or after DARWIN_APP_BUNDLE_CAPABLE_COMMIT on refs/heads/main; upgrade the node to a legacy .tar.gz build at or after 858c68838f4bf2175925e2e641bcad634fed10cd first"
                    );
                    record_presence(&agent.node);
                    continue;
                }
            }
        }

        let needs_migration_check = !has_completed_fixed_path_migration(&agent.node).await?;
        let eligibility = if needs_migration_check {
            if let Some(cached) = cached_migration_eligibility {
                cached
            } else {
                let eligibility = if sha == TRUSTED_BASELINE_SIGNER_COMMIT {
                    MigrationEligibility::Ineligible
                } else {
                    migration_eligibility(sha.to_owned()).await?
                };
                cached_migration_eligibility = Some(eligibility);
                eligibility
            }
        } else {
            MigrationEligibility::Eligible
        };

        let action = plan_macos_node_action(
            gateway,
            agent,
            sha,
            &pin.release.sha256,
            expected_binary_sha256,
            eligibility,
        )
        .await?;

        match action {
            MacosNodeAction::UpToDate => {}
            MacosNodeAction::Halted => {
                // A terminal install, signature, receipt or health failure: pause automatic
                // rollout durably so no later Mac (nor Linux) takes the build in this or any
                // later pass, including after a Gateway restart.
                let error_code = halted_error_code(agent, sha).await?;
                let paused = db::transaction(async |_| {
                    if !gate.open().await? {
                        return Ok(false);
                    }
                    super::pause_mac_install(&agent.node, sha, &error_code).await
                })
                .await?;
                if paused {
                    return Ok(MacosWait::Idle);
                }
            }
            MacosNodeAction::DeferredPreMigration => {
                tracing::info!(
                    node = %agent.node,
                    %sha,
                    "deferring initial macOS signed install until a fresh migration-capable Agent commit is selected"
                );
            }
            MacosNodeAction::Busy => {
                if !busy_nodes.iter().any(|n| n == &agent.node) {
                    busy_nodes.push(agent.node.clone());
                }
                record_presence(&agent.node);
            }
            MacosNodeAction::RetryAfter(deadline) => {
                earliest_deadline = Some(match earliest_deadline {
                    Some(existing) => existing.min(deadline),
                    None => deadline,
                });
                record_presence(&agent.node);
            }
            MacosNodeAction::WaitForPresence => {
                record_presence(&agent.node);
            }
            MacosNodeAction::DispatchUpdate { pass2 } => {
                let release_pin = pin.release.clone();
                let admitted = api::transaction(async || {
                    if !gate.open().await?
                        || macos_node_busy_with(
                            gateway,
                            &agent.node,
                            NodeLockCheck::Include,
                            None,
                            MacosBusyScope::ExclusiveOnly,
                        )
                        .await?
                    {
                        return Ok(None);
                    }
                    let Some(tool) = tools::get(agent.id).await? else {
                        return Ok(None);
                    };
                    if matches!(tool.status.as_str(), "updating" | "installing") {
                        return Ok(None);
                    }
                    if pass2 {
                        let still_pass2 = tool.desired_version.as_deref() == Some(sha)
                            && tool
                                .release
                                .as_ref()
                                .is_some_and(|r| eq_hex_digest(&r.sha256, &release_pin.sha256))
                            && tool
                                .confirmed_agent_binary()
                                .is_some_and(|b| eq_hex_digest(b, expected_binary_sha256));
                        if !still_pass2 {
                            return Ok(None);
                        }
                    }
                    let repository = tool.apt_repository_id.zip(tool.repository.as_deref());
                    let op = operations::tools::record_update(
                        &tool,
                        Some(sha),
                        repository,
                        Some(&release_pin),
                        None,
                        false,
                    )
                    .await?;
                    let deferred = (op.status == db::Status::Queued).then(|| {
                        operations::tools::DeferredUpdate {
                            tool_id: tool.id,
                            desired: Some(sha.to_owned()),
                            repository_id: tool.apt_repository_id,
                            release: Some(release_pin.clone()),
                            pinned: None,
                        }
                    });
                    Ok(Some((tool.id, op, deferred)))
                })
                .await;
                match admitted {
                    Ok(Some((id, op, deferred))) => {
                        let held = vec![Key::new(ResourceKind::Node, &agent.node)];
                        if let Some(deferred) = deferred {
                            let op_id = op.id;
                            let node_name = agent.node.clone();
                            let expected_sha = sha.to_owned();
                            let expected_tarball = pin.release.sha256.clone();
                            let expected_binary = expected_binary_sha256.to_owned();
                            operations::run(gateway, op, move |s| async move {
                                if macos_node_busy_with(
                                    &s,
                                    &node_name,
                                    NodeLockCheck::Include,
                                    Some(op_id),
                                    MacosBusyScope::ExclusiveOnly,
                                )
                                .await
                                .map_err(|err| operations::JobError::from(err.to_string()))?
                                {
                                    return Err(operations::JobError::coded(
                                        "tool.agent_update_busy",
                                        format!(
                                            "node {node_name} is busy with signing, CI, or Polar work"
                                        ),
                                    ));
                                }
                                if pass2 {
                                    let Some(tool) = tools::get(id).await.map_err(|err| {
                                        operations::JobError::from(err.to_string())
                                    })?
                                    else {
                                        return Err(operations::JobError::from(format!(
                                            "tool {id} was removed"
                                        )));
                                    };
                                    let still_pass2 = tool.desired_version.as_deref()
                                        == Some(expected_sha.as_str())
                                        && tool.release.as_ref().is_some_and(|r| {
                                            eq_hex_digest(&r.sha256, &expected_tarball)
                                        })
                                        && tool
                                            .confirmed_agent_binary()
                                            .is_some_and(|b| eq_hex_digest(b, &expected_binary));
                                    if !still_pass2 {
                                        return Err(operations::JobError::coded(
                                            "tool.state_invalid",
                                            format!(
                                                "tool {id} state changed before pass 2 update acquired node {node_name}"
                                            ),
                                        ));
                                    }
                                }
                                operations::tools::write_deferred_update(s, deferred, held).await
                            });
                        } else {
                            operations::run(gateway, op, move |s| {
                                operations::tools::write(s, id, "update", held)
                            });
                        }
                        if !busy_nodes.iter().any(|n| n == &agent.node) {
                            busy_nodes.push(agent.node.clone());
                        }
                        record_presence(&agent.node);
                    }
                    Ok(None) => {
                        if !busy_nodes.iter().any(|n| n == &agent.node) {
                            busy_nodes.push(agent.node.clone());
                        }
                        record_presence(&agent.node);
                    }
                    Err(error) if error.code == "node.busy" => {
                        if !busy_nodes.iter().any(|n| n == &agent.node) {
                            busy_nodes.push(agent.node.clone());
                        }
                        record_presence(&agent.node);
                    }
                    Err(error) => {
                        tracing::warn!(
                            node = %agent.node,
                            code = error.code,
                            "macOS agent update not admitted"
                        );
                    }
                }
            }
        }
    }

    if !busy_nodes.is_empty() || !watch_presence.is_empty() || earliest_deadline.is_some() {
        Ok(MacosWait::Wait {
            nodes: busy_nodes,
            presence: watch_presence,
            deadline: earliest_deadline,
        })
    } else {
        Ok(MacosWait::Idle)
    }
}

/// What an automatic Technician rollout moves each platform to.
#[derive(Debug, Default)]
struct Targets {
    linux: Option<String>,
    darwin: Option<String>,
    /// The promoted entries of the one snapshot both targets come from; None before the first
    /// promotion, when both platforms take the selected (latest green) commit.
    promoted: Option<promoted::Technicians>,
}

/// Why a promoted Technician rollout moved no pin.
#[derive(Debug)]
enum Refusal {
    /// The promoted release changed after the agent target was selected; select again.
    Stale,
    /// A required platform's entry, artifact or signing provenance is missing or does not verify.
    Blocked(Blocked),
}

#[derive(Debug)]
struct Blocked {
    platform: &'static str,
    sha: Option<String>,
    message: String,
    /// The artifact may still appear (signing in progress, source unavailable); recheck once
    /// signing settles.
    retryable: bool,
}

impl Blocked {
    fn new(platform: Platform, sha: Option<&str>, message: impl Into<String>) -> Self {
        Self {
            platform: platform.as_str(),
            sha: sha.map(str::to_owned),
            message: message.into(),
            retryable: false,
        }
    }

    fn from_pin_error(platform: Platform, sha: &str, error: &ApiError) -> Self {
        let retryable = match platform {
            Platform::DarwinArm64 => is_darwin_not_ready_retryable(error) == Some(true),
            Platform::LinuxX86_64 => false,
        } || error.code == "gateway.agent_asset_unavailable";
        Self {
            retryable,
            ..Self::new(
                platform,
                Some(sha),
                format!(
                    "the promoted {} artifact at {sha} is unavailable: {}: {}",
                    platform.as_str(),
                    error.code,
                    error.message
                ),
            )
        }
    }
}

impl Targets {
    /// Both Technician targets from one read of the active promotion. With a promotion, Linux takes
    /// `agent_sha` (the selected promoted entry, or the build it already runs) and macOS takes its
    /// own entry's `built_at`; without one, both take `agent_sha`. An unreadable active promotion
    /// blocks the rollout before any pin moves.
    async fn read(fleet: &State, agent_sha: Option<&str>) -> std::result::Result<Self, Refusal> {
        let Some(agent_sha) = agent_sha else {
            return Ok(Self::default());
        };
        let technicians = promoted::Technicians::active().await.map_err(|message| {
            Refusal::Blocked(Blocked::new(Platform::DarwinArm64, None, message))
        })?;
        let Some(technicians) = technicians else {
            return Ok(Self {
                linux: Some(agent_sha.to_owned()),
                darwin: Some(agent_sha.to_owned()),
                promoted: None,
            });
        };
        if agent_sha != technicians.linux.built_at
            && Some(agent_sha) != fleet.last_rolled_out_agent_sha.as_deref()
        {
            return Err(Refusal::Stale);
        }
        Ok(Self {
            linux: Some(agent_sha.to_owned()),
            darwin: Some(technicians.darwin.built_at.clone()),
            promoted: Some(technicians),
        })
    }
}

/// Binds the resolved Linux pin to the promoted `technician-linux-x86_64` entry when it is that
/// entry's build: the archive digest must be the entry's, and the pin carries the entry identity
/// the agent checks before activation. A build the fleet already runs that the promotion does not
/// list (a kept or manual build) is pinned as resolved.
fn bind_linux(
    mut pin: ResolvedPin,
    sha: &str,
    entry: &orbit_gateway_projects::github::release::manifest::Artifact,
) -> std::result::Result<Release, Blocked> {
    let blocked = |message: String| Blocked::new(Platform::LinuxX86_64, Some(sha), message);
    if pin.platform != Platform::LinuxX86_64 {
        return Err(blocked(format!(
            "the resolved Linux Technician pin is for {}",
            pin.platform.as_str()
        )));
    }
    if sha != entry.built_at {
        return Ok(pin.release);
    }
    if !constant_time_eq(pin.release.sha256.as_bytes(), entry.sha256.as_bytes()) {
        return Err(blocked(format!(
            "{}: {} {sha} has SHA-256 {}, not the promoted {}",
            promoted::DIGEST_MISMATCH,
            promoted::TECHNICIAN_LINUX,
            pin.release.sha256,
            entry.sha256
        )));
    }
    pin.release.manifest = Some(Box::new(tools::ReleaseManifest {
        component: entry.component.clone(),
        platform: entry.platform.clone(),
        binary_sha256: None,
    }));
    Ok(pin.release)
}

/// Binds the resolved Darwin pin to the promoted `technician-darwin-arm64` entry. The entry digest
/// is the unsigned Apple signing input, so it is compared only with the signing input the retained
/// signing provenance bound, never with the signed archive digest; the signed archive and signed
/// executable digests stay separate, and the pin carries the entry identity and executable digest
/// the agent checks before activation.
fn bind_darwin(
    mut pin: ResolvedPin,
    entry: &orbit_gateway_projects::github::release::manifest::Artifact,
) -> std::result::Result<ResolvedPin, Blocked> {
    let sha = entry.built_at.as_str();
    let blocked = |message: String| Blocked::new(Platform::DarwinArm64, Some(sha), message);
    if pin.platform != Platform::DarwinArm64 {
        return Err(blocked(format!(
            "the resolved macOS Technician pin is for {}",
            pin.platform.as_str()
        )));
    }
    let Some(binary) = pin.binary_sha256.clone().filter(|digest| {
        Sha256Hex::parse(&digest.to_ascii_lowercase()).is_some()
            && !eq_hex_digest(digest, &pin.release.sha256)
    }) else {
        return Err(blocked(
            "the retained signed macOS Technician has no executable SHA-256 distinct from its archive"
                .into(),
        ));
    };
    let bound = pin
        .signing_input_sha256
        .as_deref()
        .is_some_and(|input| constant_time_eq(input.as_bytes(), entry.sha256.as_bytes()));
    if !bound {
        return Err(blocked(format!(
            "the retained signed macOS Technician at {sha} was signed from input {}, not the promoted {} signing input {}",
            pin.signing_input_sha256.as_deref().unwrap_or("(none)"),
            promoted::TECHNICIAN_DARWIN,
            entry.sha256
        )));
    }
    pin.release.manifest = Some(Box::new(tools::ReleaseManifest {
        component: entry.component.clone(),
        platform: entry.platform.clone(),
        binary_sha256: Some(binary),
    }));
    Ok(pin)
}

/// Records a promoted Technician rollout refused before any pin moved. Nothing is admitted and no
/// rollout attempt is recorded, so retry budgets are untouched and nothing reports success.
async fn block(
    gate: &Gate<'_>,
    blocked: Blocked,
    darwin_sha: Option<String>,
) -> Result<RolloutOutcome> {
    tracing::error!(
        platform = blocked.platform,
        sha = ?blocked.sha,
        retryable = blocked.retryable,
        message = %blocked.message,
        "blocking the promoted Technician rollout; no Linux or macOS pin moves"
    );
    db::transaction(async |_| {
        if gate.open().await? {
            let mut tick = super::Tick::new(super::TickResult::Failed);
            tick.sha = blocked.sha.clone();
            tick.error_code = Some(promoted::TECHNICIAN_BLOCKED.into());
            tick.message = Some(format!("{}: {}", blocked.platform, blocked.message));
            super::save_tick(&tick, None).await?;
        }
        Ok(())
    })
    .await?;
    Ok(RolloutOutcome {
        work: Work::Idle,
        macos_wait: if blocked.retryable {
            MacosWait::DeferredRetryable
        } else {
            MacosWait::Idle
        },
        darwin_sha,
    })
}

/// Resolve any asset before acquiring node locks. Recheck the batch under the admission transaction.
///
/// Under a promotion, both platforms' required artifacts are resolved and bound to their promoted
/// entries before either platform's pin moves; a missing or unverified one blocks the whole
/// rollout. Before the first promotion a commit without a macOS build still rolls out to Linux.
#[expect(
    clippy::too_many_arguments,
    reason = "injectable pin, migration, and app-bundle ancestry hooks for deterministic tests"
)]
pub(super) async fn roll_out<P, M, MF, B, BF>(
    gateway: &AppState,
    fleet: &State,
    gateway_sha: &str,
    agent_sha: Option<&str>,
    gate: &Gate<'_>,
    mut resolve_pin: impl FnMut(String, Platform) -> P + Send,
    migration_eligibility: M,
    app_bundle_eligibility: B,
) -> Result<RolloutOutcome>
where
    P: Future<Output = ApiResult<ResolvedPin>> + Send,
    M: FnMut(String) -> MF + Send,
    MF: Future<Output = Result<MigrationEligibility>> + Send,
    B: FnMut(String) -> BF + Send,
    BF: Future<Output = Result<MigrationEligibility>> + Send,
{
    let gateway_changed = fleet.gateway_changed(gateway_sha);
    let agent_changed = fleet.last_rolled_out_agent_sha.as_deref() != agent_sha;
    let uncovered = |batch: &Batch| !fleet.covers(gateway_sha, agent_sha, &batch.nodes);
    let targets = match Targets::read(fleet, agent_sha).await {
        Ok(targets) => targets,
        Err(Refusal::Stale) => {
            return Ok(RolloutOutcome {
                work: Work::Recheck,
                macos_wait: MacosWait::Idle,
                darwin_sha: None,
            });
        }
        Err(Refusal::Blocked(blocked)) => return block(gate, blocked, None).await,
    };
    let linux_sha = targets.linux.as_deref();
    let darwin_sha = targets.darwin.clone();
    let batch = Batch::select(gateway, linux_sha, darwin_sha.as_deref()).await?;

    // Preflight every required platform before any pin moves.
    let mut darwin_pin = None;
    let mut linux_pin = None;
    if let Some(technicians) = &targets.promoted {
        let preflight = async {
            if let Some(sha) = darwin_sha.as_deref().filter(|_| !batch.macos.is_empty()) {
                let pin = resolve_pin(sha.to_owned(), Platform::DarwinArm64)
                    .await
                    .map_err(|error| Blocked::from_pin_error(Platform::DarwinArm64, sha, &error))?;
                darwin_pin = Some(bind_darwin(pin, &technicians.darwin)?);
            }
            if let Some(sha) = linux_sha.filter(|_| !batch.repin.is_empty()) {
                let pin = resolve_pin(sha.to_owned(), Platform::LinuxX86_64)
                    .await
                    .map_err(|error| Blocked::from_pin_error(Platform::LinuxX86_64, sha, &error))?;
                linux_pin = Some(bind_linux(pin, sha, &technicians.linux)?);
            }
            Ok::<_, Blocked>(())
        };
        if let Err(blocked) = preflight.await {
            return block(gate, blocked, darwin_sha).await;
        }
    }

    let macos_wait = if let Some(sha) = darwin_sha.as_deref()
        && !batch.macos.is_empty()
    {
        let pin = match darwin_pin.take() {
            Some(pin) => Ok(pin),
            None => resolve_pin(sha.to_owned(), Platform::DarwinArm64).await,
        };
        update_macos(
            gateway,
            gate,
            sha,
            &batch.macos,
            pin,
            migration_eligibility,
            app_bundle_eligibility,
        )
        .await?
    } else {
        MacosWait::Idle
    };
    if let Some(work) = retry(gateway, fleet, gateway_sha, agent_sha, gate).await? {
        return Ok(RolloutOutcome {
            work,
            macos_wait,
            darwin_sha,
        });
    }
    if !batch.needs_rollout(gateway_changed, agent_changed, uncovered(&batch)) {
        return Ok(RolloutOutcome {
            work: Work::Idle,
            macos_wait,
            darwin_sha,
        });
    }
    let mut rollout =
        Rollout::new(gateway_sha, agent_sha, batch.nodes).continuing(fleet.latest.as_ref());
    let pin = if let Some(sha) = linux_sha.filter(|_| !batch.repin.is_empty()) {
        Some(match linux_pin.take() {
            Some(release) => Ok(release),
            None => resolve_pin(sha.to_owned(), Platform::LinuxX86_64)
                .await
                .map(|resolved| resolved.release),
        })
    } else {
        None
    };
    let result = api::transaction(async || {
        if !gate.open().await? {
            return Ok(Work::Idle);
        }
        let batch = Batch::select(gateway, linux_sha, darwin_sha.as_deref()).await?;
        if !batch.needs_rollout(gateway_changed, agent_changed, uncovered(&batch)) {
            return Ok(Work::Idle);
        }
        rollout.nodes = batch.nodes;
        let pin = if batch.repin.is_empty() {
            None
        } else {
            let Some(pin) = pin else {
                // A node joined or lost its pin after the prepare read.
                return Ok(Work::Recheck);
            };
            Some(pin)
        };
        let resolved_pin = match pin {
            Some(Ok(release)) => {
                agent_sha.map(|sha| crate::operations::converge::DeferredAgentPin {
                    sha: sha.to_owned(),
                    release,
                })
            }
            Some(Err(err)) => {
                // Preserve `operation.target_busy` precedence before reporting a pin error.
                crate::api::nodes::ensure_no_node_claim(gateway, &rollout.nodes)?;
                for node in &rollout.nodes {
                    crate::api::nodes::ensure_no_running_node_operation(node).await?;
                }
                return Err(err);
            }
            None => None,
        };
        let admitted = converge::admit_many_with_pin(
            gateway,
            &rollout.nodes,
            // Automatic convergence is never full, also for a new Gateway: only drifted roles reconcile.
            false,
            &batch.repin,
            resolved_pin,
        )
        .await?;
        rollout.operation_id = Some(admitted.operation.id);
        save(&rollout).await?;
        Ok(Work::Fleet(admitted))
    })
    .await;
    let error = match result {
        Ok(work) => {
            return Ok(RolloutOutcome {
                work,
                macos_wait,
                darwin_sha,
            });
        }
        Err(error) => error,
    };
    let busy = error.code == "operation.target_busy";
    rollout.operation_id = None;
    rollout.fail(
        if busy { Status::Busy } else { Status::Failed },
        error.code,
        &error.message,
    );
    let work = db::transaction(async |_| {
        if !gate.open().await? {
            return Ok(Work::Idle);
        }
        save(&rollout).await?;
        Ok(if busy {
            Work::Busy(rollout.nodes)
        } else {
            Work::Idle
        })
    })
    .await?;
    Ok(RolloutOutcome {
        work,
        macos_wait,
        darwin_sha,
    })
}

#[cfg(test)]
mod tests;
