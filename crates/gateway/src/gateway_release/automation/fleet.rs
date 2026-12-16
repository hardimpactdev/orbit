//! Fleet rollout planning and its durable converge outcome.

use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use orbit_gateway_core::{
    api::constant_time_eq,
    db::activities::{self, NewActivity},
    release_assets::DARWIN_ASSET_NOT_READY,
};
use orbit_proto::{
    InstallOutcome,
    macos_signing::{SIGNING_HOST, Sha256Hex, is_valid_source_commit},
    polar_release::POLAR_HOST,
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
    gateway_release::{
        macos_signing::auto::{
            MACOS_FIXED_PATH_AUDIT_COMMAND, PRE_MIGRATION_MAIN_COMMIT,
            TRUSTED_BASELINE_SIGNER_COMMIT,
        },
        polar::polar_lock_key,
    },
    github::release::Platform,
    locks::{Key, ResourceKind},
    operations,
};

use super::{Gate, Work, decode, json_error};

/// Canonical canary macOS host that must be healthy, confirmed, and migrated before `mini`.
const CANARY_MAC_HOST: &str = POLAR_HOST;

/// Maximum bounded recovery retries when a macOS `tool.update` pass is interrupted by a Gateway
/// restart, transient disconnect, or lingering legacy swap helper (`tool.agent_update_busy`).
const MAX_INTERRUPTED_MACOS_RETRIES: usize = 3;

/// Short cooldown before retrying after `tool.agent_update_busy` so a lingering `112da45a` swap
/// LaunchDaemon has time to exit cleanly without burning all retries in milliseconds.
const BUSY_HELPER_RETRY_COOLDOWN: Duration = Duration::from_secs(3);

/// Optional environment variable specifying an explicit minimum 40-char commit SHA on `main`
/// required before unmigrated macOS nodes may perform their initial fixed-path migration install.
pub(super) const DARWIN_FIXED_PATH_MIN_COMMIT_ENV: &str = "ORBIT_DARWIN_FIXED_PATH_MIN_COMMIT";

/// Audit path recorded alongside [`MACOS_FIXED_PATH_AUDIT_COMMAND`].
const MIGRATION_AUDIT_PATH: &str = "/api/v1/gateway/release-automation";

/// Verified agent release pin resolved for one platform.
///
/// For `Platform::DarwinArm64`, `binary_sha256` MUST carry the verified retained signed executable
/// SHA-256 (distinct from `release.sha256`, which is the signed tarball SHA-256).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ResolvedPin {
    pub release: Release,
    pub binary_sha256: Option<String>,
}

impl ResolvedPin {
    pub(super) fn linux(release: Release) -> Self {
        Self {
            release,
            binary_sha256: None,
        }
    }

    pub(super) fn darwin(release: Release, binary_sha256: String) -> Self {
        Self {
            release,
            binary_sha256: Some(binary_sha256),
        }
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
    match gateway.presence.online_heartbeat(node) {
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
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Status {
    Busy,
    Running,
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
        }
    }

    fn fail(&mut self, status: Status, code: &str, message: &str) {
        self.status = status;
        self.finished_at = Some(Utc::now());
        self.error_code = Some(code.to_owned());
        self.message = Some(orbit_redact::redact_credentials(message));
    }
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
        } else {
            rollout.fail(
                Status::Failed,
                operation
                    .error_code
                    .as_deref()
                    .unwrap_or("gateway.fleet_rollout_failed"),
                operation
                    .error
                    .as_deref()
                    .unwrap_or("Fleet convergence failed."),
            );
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

/// During a deferred rollout, watch the same lock map Operations wake as they finish.
pub(super) async fn wait_until_available(gateway: &AppState, names: &[String]) -> Result<()> {
    let mut releases = gateway.locks.releases(None);
    loop {
        let mut busy = false;
        for name in names {
            if gateway.locks.held(&Key::new(ResourceKind::Node, name))
                || db::has_running_node_operation(name).await?
            {
                busy = true;
                break;
            }
        }
        if !busy || !releases.next().await {
            return Ok(());
        }
    }
}

/// Waits without polling for a deferred macOS rollout: wakes as soon as any blocking lock or
/// active CI/signing/Polar/update operation clears on `nodes`, or any tracked macOS node changes
/// presence/heartbeat posture.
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
            if macos_node_busy_with_work(gateway, name).await? {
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

/// Returns `true` when `node` currently has any active node/tool operation, swap, CI Scale Set
/// job, macOS signing run, Polar release, or other open operation targeting `node`.
pub(super) async fn macos_node_busy_with_work(gateway: &AppState, node: &str) -> Result<bool> {
    if gateway.locks.held(&Key::new(ResourceKind::Node, node))
        || gateway
            .locks
            .held(&Key::new(ResourceKind::MacosSigning, node))
        || gateway
            .locks
            .held(&Key::new(ResourceKind::CiScaleSet, format!("node:{node}")))
        || (node == CANARY_MAC_HOST && gateway.locks.held(&polar_lock_key()))
    {
        return Ok(true);
    }
    if gateway
        .presence
        .online_heartbeat(node)
        .and_then(|hb| hb.install)
        .is_some_and(|install| install.outcome == InstallOutcome::Swapping)
    {
        return Ok(true);
    }
    if db::has_running_node_operation(node).await? {
        return Ok(true);
    }
    let open_op: Option<i64> = db::sql(
        "SELECT 1
         FROM operations
         WHERE node = ?1
           AND status IN ('queued', 'running')
         LIMIT 1",
    )?
    .bind(node)
    .scalar()
    .await?;
    if open_op.is_some() {
        return Ok(true);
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

fn macos_node_priority(name: &str) -> (u8, &str) {
    if name == CANARY_MAC_HOST {
        (0, name)
    } else if name == SIGNING_HOST {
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

async fn has_migration_audit(node: &str, sha: &str, outcome: &str, op_id: Uuid) -> Result<bool> {
    let found: Option<i64> = db::sql(
        "SELECT 1
         FROM activities
         WHERE command = ?1
           AND target_type = 'macos_agent_migration'
           AND target_node = ?2
           AND target_id = ?3
           AND operation_id = ?4
           AND json_extract(properties, '$.outcome') = ?5
         LIMIT 1",
    )?
    .bind(MACOS_FIXED_PATH_AUDIT_COMMAND)
    .bind(node)
    .bind(format!("{node}:{sha}"))
    .bind(op_id.to_string())
    .bind(outcome)
    .scalar()
    .await?;
    Ok(found.is_some())
}

struct MigrationAudit<'a> {
    node: &'a str,
    sha: &'a str,
    outcome: &'a str,
    status: &'static str,
    error_code: Option<&'a str>,
    message: Option<&'a str>,
    operation_id: Uuid,
    properties: Value,
}

async fn record_migration_audit_if_new(audit: MigrationAudit<'_>) -> Result<()> {
    if has_migration_audit(audit.node, audit.sha, audit.outcome, audit.operation_id).await? {
        return Ok(());
    }
    activities::insert(&NewActivity {
        request_id: Uuid::new_v4().to_string(),
        command: MACOS_FIXED_PATH_AUDIT_COMMAND.into(),
        method: "SYSTEM".into(),
        path: MIGRATION_AUDIT_PATH.into(),
        status: audit.status,
        http_status: Some(if audit.status == "succeeded" {
            200
        } else {
            409
        }),
        error_code: audit.error_code.map(str::to_owned),
        message: audit.message.map(orbit_redact::redact_credentials),
        caller_node: None,
        caller_ip: None,
        target_node: Some(audit.node.to_owned()),
        target_type: Some("macos_agent_migration".into()),
        target_id: Some(format!("{}:{}", audit.node, audit.sha)),
        operation_id: Some(audit.operation_id.to_string()),
        duration_ms: 0,
        properties: audit.properties,
        created_at: Utc::now(),
    })
    .await?;
    Ok(())
}

/// Recent `tool.update` operations for one macOS node's core `orbit-agent` Tool targeting `sha`.
struct NodeTargetOps {
    pass1: Vec<Operation>,
    pass2: Vec<Operation>,
}

async fn load_macos_target_ops(
    node: &str,
    sha: &str,
    tarball_sha256: &str,
) -> Result<NodeTargetOps> {
    let rows = db::sql(
        "SELECT id
         FROM operations
         WHERE node = ?1
           AND kind = ?2
           AND json_extract(params, '$.manager') = ?3
           AND json_extract(params, '$.package') = ?4
           AND json_extract(params, '$.desired_version') = ?5
         ORDER BY rowid ASC",
    )?
    .bind(node)
    .bind(operations::tools::UPDATE)
    .bind(tools::AGENT_MANAGER)
    .bind(tools::AGENT_PACKAGE)
    .bind(sha)
    .select()
    .await?;

    let mut pass1 = Vec::new();
    let mut pass2 = Vec::new();
    for row in rows {
        let raw_id: String = row.try_get(0)?;
        let Ok(id) = Uuid::parse_str(&raw_id) else {
            continue;
        };
        let Some(op) = db::get_operation(id).await? else {
            continue;
        };
        let prev = op.input.get("previous");
        let prev_version = prev
            .and_then(|v| v.get("desired_version"))
            .and_then(Value::as_str);
        let prev_tarball = prev
            .and_then(|v| v.get("release"))
            .and_then(|v| v.get("sha256"))
            .and_then(Value::as_str);
        let is_same_sha_pin = prev_version == Some(sha)
            && prev_tarball.is_some_and(|prev_sha| eq_hex_digest(prev_sha, tarball_sha256));
        if is_same_sha_pin {
            pass2.push(op);
        } else {
            pass1.push(op);
        }
    }
    Ok(NodeTargetOps { pass1, pass2 })
}

fn op_confirms_signed_binary(
    op: &Operation,
    sha: &str,
    tarball_sha256: &str,
    binary_sha256: &str,
) -> bool {
    if op.status != db::Status::Succeeded {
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

fn op_install_id(op: &Operation) -> Option<Uuid> {
    op.result
        .as_ref()
        .and_then(|res| res.get("install_id"))
        .and_then(Value::as_str)
        .and_then(|raw| Uuid::parse_str(raw).ok())
}

fn op_outcome(op: &Operation) -> Option<&str> {
    op.result
        .as_ref()
        .and_then(|res| res.get("outcome"))
        .and_then(Value::as_str)
}

async fn pass1_upgraded_from_legacy_or_baseline(op: &Operation) -> Result<bool> {
    let Some(prev_version) = op
        .input
        .get("previous")
        .and_then(|v| v.get("desired_version"))
        .and_then(Value::as_str)
    else {
        return Ok(true);
    };
    if matches!(
        prev_version,
        TRUSTED_BASELINE_SIGNER_COMMIT | PRE_MIGRATION_MAIN_COMMIT
    ) {
        return Ok(true);
    }
    let policy = orbit_gateway_core::macos_signing::BinaryTarget::DarwinTechnician.policy();
    let prev_signed: Option<i64> = db::sql(
        "SELECT 1
         FROM operations
         WHERE kind = ?1
           AND status = 'succeeded'
           AND json_extract(result, '$.policy') = ?2
           AND json_extract(result, '$.receipt.source_commit') = ?3
         LIMIT 1",
    )?
    .bind(orbit_proto::action::MACOS_APP_SIGN)
    .bind(policy.id)
    .bind(prev_version)
    .scalar()
    .await?;
    Ok(prev_signed.is_none())
}

enum Pass2Settlement {
    Pending,
    Migrated,
    FailedNoSwap,
}

/// Inspects settled Pass 2 operations for `(node, sha, tarball_sha256, binary_sha256)` and
/// durably records either `migrated` or `failed` in `activities` so restarts never loop.
async fn settle_pass2_migration(
    gateway: &AppState,
    node: &str,
    sha: &str,
    tarball_sha256: &str,
    binary_sha256: &str,
    pass1_succeeded: &Operation,
    pass2_ops: &[Operation],
) -> Result<Pass2Settlement> {
    let pass1_install_id = op_install_id(pass1_succeeded);
    let legacy_origin = pass1_upgraded_from_legacy_or_baseline(pass1_succeeded).await?;
    let hb_install = gateway
        .presence
        .online_heartbeat(node)
        .and_then(|hb| hb.install);

    let mut had_prior_pass2_attempt = false;
    for op in pass2_ops {
        if op_confirms_signed_binary(op, sha, tarball_sha256, binary_sha256) {
            let pass2_install_id = op_install_id(op);
            let outcome = op_outcome(op);
            let swapped_distinct = outcome == Some("applied")
                && pass2_install_id.is_some()
                && pass2_install_id != pass1_install_id;
            let hb_confirms_distinct_swap = hb_install.as_ref().is_some_and(|install| {
                install.outcome == InstallOutcome::Installed
                    && install.version == sha
                    && Some(install.id) != pass1_install_id
            });
            let unchanged_valid = outcome == Some("unchanged")
                && (!legacy_origin || had_prior_pass2_attempt || hb_confirms_distinct_swap);

            if swapped_distinct || unchanged_valid {
                record_migration_audit_if_new(MigrationAudit {
                    node,
                    sha,
                    outcome: "migrated",
                    status: "succeeded",
                    error_code: None,
                    message: Some("macOS agent fixed-path migration confirmed"),
                    operation_id: op.id,
                    properties: json!({
                        "outcome": "migrated",
                        "node": node,
                        "source_commit": sha,
                        "tarball_sha256": tarball_sha256,
                        "binary_sha256": binary_sha256,
                        "pass1_operation_id": pass1_succeeded.id.to_string(),
                        "pass1_install_id": pass1_install_id.map(|id| id.to_string()),
                        "pass2_operation_id": op.id.to_string(),
                        "pass2_install_id": pass2_install_id.map(|id| id.to_string()),
                        "pass2_outcome": outcome,
                    }),
                })
                .await?;
                return Ok(Pass2Settlement::Migrated);
            }

            let msg = format!(
                "second same-SHA tool.update on {node} for {sha} returned {:?} without a distinct fixed-path swap after legacy install",
                outcome
            );
            tracing::warn!(%node, %sha, operation_id = %op.id, %msg);
            record_migration_audit_if_new(MigrationAudit {
                node,
                sha,
                outcome: "failed",
                status: "failed",
                error_code: Some("tool.agent_fixed_path_migration_not_performed"),
                message: Some(&msg),
                operation_id: op.id,
                properties: json!({
                    "outcome": "failed",
                    "node": node,
                    "source_commit": sha,
                    "tarball_sha256": tarball_sha256,
                    "binary_sha256": binary_sha256,
                    "pass1_operation_id": pass1_succeeded.id.to_string(),
                    "pass1_install_id": pass1_install_id.map(|id| id.to_string()),
                    "pass2_operation_id": op.id.to_string(),
                    "pass2_outcome": outcome,
                }),
            })
            .await?;
            return Ok(Pass2Settlement::FailedNoSwap);
        }
        had_prior_pass2_attempt = true;
    }

    Ok(Pass2Settlement::Pending)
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
    let Some(hb) = gateway.presence.online_heartbeat(node_name) else {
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
    let Some(tool) = tools::find(node_name, tools::AGENT_MANAGER, tools::AGENT_PACKAGE).await?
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
    if macos_node_busy_with_work(gateway, node_name).await? {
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

fn evaluate_pass_retry(ops: &[Operation]) -> RetryVerdict {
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
            let interrupted_count = ops
                .iter()
                .filter(|op| {
                    op.status == db::Status::Failed
                        && is_interrupted_or_transient_tool_error(op.error_code.as_deref())
                })
                .count();
            if interrupted_count >= MAX_INTERRUPTED_MACOS_RETRIES {
                return RetryVerdict::Halted;
            }
            if last.error_code.as_deref() == Some("tool.agent_update_busy") {
                let finished = last.finished_at.unwrap_or(last.created_at);
                let retry_at = finished
                    + TimeDelta::from_std(BUSY_HELPER_RETRY_COOLDOWN)
                        .unwrap_or_else(|_| TimeDelta::seconds(3));
                let now = Utc::now();
                if now < retry_at {
                    let remaining = (retry_at - now)
                        .to_std()
                        .unwrap_or(Duration::from_millis(50));
                    return RetryVerdict::CoolingDown(Instant::now() + remaining);
                }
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
    migration_allowed: bool,
) -> Result<MacosNodeAction> {
    if macos_node_busy_with_work(gateway, &tool.node).await?
        || matches!(tool.status.as_str(), "updating" | "installing")
    {
        return Ok(MacosNodeAction::Busy);
    }

    let ops = load_macos_target_ops(&tool.node, sha, tarball_sha256).await?;
    let mut migrated = has_completed_fixed_path_migration(&tool.node).await?;

    if !migrated
        && let Some(pass1_ok) = ops
            .pass1
            .iter()
            .rev()
            .find(|op| op_confirms_signed_binary(op, sha, tarball_sha256, binary_sha256))
    {
        match settle_pass2_migration(
            gateway,
            &tool.node,
            sha,
            tarball_sha256,
            binary_sha256,
            pass1_ok,
            &ops.pass2,
        )
        .await?
        {
            Pass2Settlement::Migrated => migrated = true,
            Pass2Settlement::FailedNoSwap => return Ok(MacosNodeAction::Halted),
            Pass2Settlement::Pending => {}
        }
    }

    if migrated {
        if macos_node_healthy_on(gateway, &tool.node, sha, tarball_sha256, binary_sha256).await? {
            return Ok(MacosNodeAction::UpToDate);
        }
        // Check combined operations for this target commit on an already-migrated node.
        let mut all_ops: Vec<Operation> = ops.pass1.into_iter().chain(ops.pass2).collect();
        all_ops.sort_by_key(|op| op.created_at);
        match evaluate_pass_retry(&all_ops) {
            RetryVerdict::Busy => return Ok(MacosNodeAction::Busy),
            RetryVerdict::CoolingDown(deadline) => {
                return Ok(MacosNodeAction::RetryAfter(deadline));
            }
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

    // Unmigrated node: two-pass fixed-path migration.
    let pass1_succeeded = ops
        .pass1
        .iter()
        .rev()
        .find(|op| op_confirms_signed_binary(op, sha, tarball_sha256, binary_sha256));

    if let Some(pass1_op) = pass1_succeeded {
        // Ensure Pass 1's operation is terminally settled before issuing Pass 2.
        if pass1_op.finished_at.is_none() {
            return Ok(MacosNodeAction::Busy);
        }
        // Pass 1 settled: check Pass 2 eligibility and retry guard.
        match evaluate_pass_retry(&ops.pass2) {
            RetryVerdict::Busy => return Ok(MacosNodeAction::Busy),
            RetryVerdict::CoolingDown(deadline) => {
                return Ok(MacosNodeAction::RetryAfter(deadline));
            }
            RetryVerdict::Halted => return Ok(MacosNodeAction::Halted),
            RetryVerdict::Allow => {}
        }
        if tool.status == "failed"
            && !is_interrupted_or_transient_tool_error(tool.error_code.as_deref())
        {
            return Ok(MacosNodeAction::Halted);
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
        let Some(hb) = gateway.presence.online_heartbeat(&tool.node) else {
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

    // Pass 1 has not succeeded yet: require fresh migration-capable commit first.
    if !migration_allowed {
        return Ok(MacosNodeAction::DeferredPreMigration);
    }
    match evaluate_pass_retry(&ops.pass1) {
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
    Ok(MacosNodeAction::DispatchUpdate { pass2: false })
}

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

fn risk(node: &db::Node) -> u8 {
    node.roles
        .iter()
        .map(|role| match role.role.as_str() {
            "ingress" => 4,
            "app-prod" => 3,
            "database" | "websocket" | "vpn" => 2,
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

impl Batch {
    async fn select(gateway: &AppState, agent_sha: Option<&str>) -> Result<Self> {
        let mut nodes = db::list_nodes(None, i64::MAX as usize).await?;
        nodes.retain(|node| eligible(gateway, node));
        nodes.sort_by(|a, b| risk(a).cmp(&risk(b)).then_with(|| a.name.cmp(&b.name)));
        let mut batch = Self {
            nodes: Vec::with_capacity(nodes.len()),
            repin: Vec::new(),
            macos: Vec::new(),
            behind: false,
        };
        for node in nodes {
            let linux = converges(&node);
            if let Some(sha) = agent_sha
                && let Some(tool) =
                    tools::find(&node.name, tools::AGENT_MANAGER, tools::AGENT_PACKAGE).await?
            {
                if !linux {
                    if !macos_tool_settled_and_migrated(gateway, &tool, sha).await? {
                        batch.macos.push(tool);
                    }
                    continue;
                }
                if !outdated(&tool, sha) {
                    let heartbeat = gateway.presence.online_heartbeat(&node.name);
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
        batch
            .macos
            .sort_by(|a, b| macos_node_priority(&a.node).cmp(&macos_node_priority(&b.node)));
        Ok(batch)
    }

    fn needs_rollout(&self, full: bool, agent_changed: bool) -> bool {
        !self.nodes.is_empty() && (full || agent_changed || self.behind || !self.repin.is_empty())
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
    let Some(hb) = gateway.presence.online_heartbeat(&tool.node) else {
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
/// - No version suffix and no unsigned fallback; `DARWIN_ASSET_NOT_READY` defers Darwin only
///   without pausing Linux.
/// - First install on unmigrated Macs requires a fresh migration-capable commit (`migration_allowed`).
/// - Sequences `nick` healthy, confirmed, and migrated strictly before `mini`.
/// - Refuses swaps during active CI, signing, Polar, or other release work.
/// - Runs a second idempotent same signed SHA+pin `tool.update` after Pass 1 settles to move from
///   the legacy `112da45a` versioned layout to the fixed live path, then upgrades directly thereafter.
async fn update_macos<M, MF>(
    gateway: &AppState,
    gate: &Gate<'_>,
    sha: &str,
    agents: &[Tool],
    pin: ApiResult<ResolvedPin>,
    mut migration_allowed: M,
) -> Result<MacosWait>
where
    M: FnMut(String) -> MF + Send,
    MF: Future<Output = Result<bool>> + Send,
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

    let canary_registered = db::get_node(CANARY_MAC_HOST)
        .await?
        .is_some_and(|node| node.platform == "macos" && node.agent);

    let mut cached_migration_allowed: Option<bool> = None;
    let mut busy_nodes: Vec<String> = Vec::new();
    let mut watch_presence: Vec<(String, NodePresenceSnapshot)> = Vec::new();
    let mut earliest_deadline: Option<Instant> = None;
    let mut record_presence = |name: &str| {
        if !watch_presence.iter().any(|(existing, _)| existing == name) {
            watch_presence.push((name.to_owned(), snapshot_node_presence(gateway, name)));
        }
    };

    for agent in agents {
        if agent.node == SIGNING_HOST && canary_registered {
            let canary_ready = macos_node_healthy_on(
                gateway,
                CANARY_MAC_HOST,
                sha,
                &pin.release.sha256,
                expected_binary_sha256,
            )
            .await?
                && has_completed_fixed_path_migration(CANARY_MAC_HOST).await?;
            if !canary_ready {
                tracing::info!(
                    %sha,
                    "deferring mini Technician update until canary nick is healthy, confirmed, and migrated"
                );
                if macos_node_busy_with_work(gateway, CANARY_MAC_HOST).await?
                    && !busy_nodes.iter().any(|n| n == CANARY_MAC_HOST)
                {
                    busy_nodes.push(CANARY_MAC_HOST.to_owned());
                }
                record_presence(CANARY_MAC_HOST);
                continue;
            }
        }

        let needs_migration_check = !has_completed_fixed_path_migration(&agent.node).await?;
        let allowed = if needs_migration_check {
            if let Some(allowed) = cached_migration_allowed {
                allowed
            } else {
                let allowed = sha != TRUSTED_BASELINE_SIGNER_COMMIT
                    && sha != PRE_MIGRATION_MAIN_COMMIT
                    && migration_allowed(sha.to_owned()).await?;
                cached_migration_allowed = Some(allowed);
                allowed
            }
        } else {
            true
        };

        let action = plan_macos_node_action(
            gateway,
            agent,
            sha,
            &pin.release.sha256,
            expected_binary_sha256,
            allowed,
        )
        .await?;

        match action {
            MacosNodeAction::UpToDate | MacosNodeAction::Halted => {}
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
                let Ok(claim) = gateway
                    .locks
                    .try_claim_all(ResourceKind::Node, std::slice::from_ref(&agent.node))
                else {
                    if !busy_nodes.iter().any(|n| n == &agent.node) {
                        busy_nodes.push(agent.node.clone());
                    }
                    record_presence(&agent.node);
                    continue;
                };
                let release_pin = pin.release.clone();
                let admitted = api::transaction(async || {
                    if !gate.open().await?
                        || macos_node_busy_excluding_node_lock(gateway, &agent.node).await?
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
                    )
                    .await?;
                    Ok(Some((tool.id, op)))
                })
                .await;
                match admitted {
                    Ok(Some((id, op))) => {
                        let held = claim.keys().to_vec();
                        operations::run_held(gateway, op, claim, move |s| {
                            operations::tools::write(s, id, "update", held)
                        });
                        if !busy_nodes.iter().any(|n| n == &agent.node) {
                            busy_nodes.push(agent.node.clone());
                        }
                        record_presence(&agent.node);
                    }
                    Ok(None) => {
                        drop(claim);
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

/// Same active-work guard as [`macos_node_busy_with_work`], called after this caller already holds
/// the exclusive `ResourceKind::Node` claim for `node` inside its admission transaction.
async fn macos_node_busy_excluding_node_lock(gateway: &AppState, node: &str) -> Result<bool> {
    if gateway
        .locks
        .held(&Key::new(ResourceKind::MacosSigning, node))
        || gateway
            .locks
            .held(&Key::new(ResourceKind::CiScaleSet, format!("node:{node}")))
        || (node == CANARY_MAC_HOST && gateway.locks.held(&polar_lock_key()))
    {
        return Ok(true);
    }
    if gateway
        .presence
        .online_heartbeat(node)
        .and_then(|hb| hb.install)
        .is_some_and(|install| install.outcome == InstallOutcome::Swapping)
    {
        return Ok(true);
    }
    if db::has_running_node_operation(node).await? {
        return Ok(true);
    }
    let open_op: Option<i64> = db::sql(
        "SELECT 1
         FROM operations
         WHERE node = ?1
           AND status IN ('queued', 'running')
         LIMIT 1",
    )?
    .bind(node)
    .scalar()
    .await?;
    if open_op.is_some() {
        return Ok(true);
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

/// Resolve any asset before acquiring node locks. Recheck the batch under the admission transaction.
pub(super) async fn roll_out<P, M, MF>(
    gateway: &AppState,
    fleet: &State,
    gateway_sha: &str,
    agent_sha: Option<&str>,
    gate: &Gate<'_>,
    mut resolve_pin: impl FnMut(String, Platform) -> P + Send,
    migration_allowed: M,
) -> Result<RolloutOutcome>
where
    P: Future<Output = ApiResult<ResolvedPin>> + Send,
    M: FnMut(String) -> MF + Send,
    MF: Future<Output = Result<bool>> + Send,
{
    let full = fleet.gateway_changed(gateway_sha);
    let agent_changed = fleet.last_rolled_out_agent_sha.as_deref() != agent_sha;
    let batch = Batch::select(gateway, agent_sha).await?;
    let macos_wait = if let Some(sha) = agent_sha
        && !batch.macos.is_empty()
    {
        let pin = resolve_pin(sha.to_owned(), Platform::DarwinArm64).await;
        update_macos(gateway, gate, sha, &batch.macos, pin, migration_allowed).await?
    } else {
        MacosWait::Idle
    };
    if !batch.needs_rollout(full, agent_changed) {
        return Ok(RolloutOutcome {
            work: Work::Idle,
            macos_wait,
        });
    }
    let mut rollout = Rollout::new(gateway_sha, agent_sha, batch.nodes);
    let pin = if let Some(sha) = agent_sha.filter(|_| !batch.repin.is_empty()) {
        Some(
            resolve_pin(sha.to_owned(), Platform::LinuxX86_64)
                .await
                .map(|resolved| resolved.release),
        )
    } else {
        None
    };
    let result = api::transaction(async || {
        if !gate.open().await? {
            return Ok(Work::Idle);
        }
        let batch = Batch::select(gateway, agent_sha).await?;
        if !batch.needs_rollout(full, agent_changed) {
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
        let admitted = converge::admit_many(gateway, &rollout.nodes, full).await?;
        if let Some(pin) = pin {
            let pin = pin?;
            for tool in &batch.repin {
                tools::set_intent(
                    tool.id,
                    agent_sha,
                    tool.apt_repository_id,
                    Some(&pin),
                    &tool.status,
                    Utc::now(),
                )
                .await?;
            }
        }
        rollout.operation_id = Some(admitted.operation.id);
        save(&rollout).await?;
        Ok(Work::Fleet(admitted))
    })
    .await;
    let error = match result {
        Ok(work) => {
            return Ok(RolloutOutcome { work, macos_wait });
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
    Ok(RolloutOutcome { work, macos_wait })
}

#[cfg(test)]
mod tests;
