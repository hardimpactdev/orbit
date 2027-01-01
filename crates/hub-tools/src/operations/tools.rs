//! Tool jobs: install, update, remove and converge a node's Tools, and add or remove its apt
//! repositories. Each sends one agent action (`docs/concepts/tools.mdx`) and records what the agent
//! answers on the Tool or repository record.
//!
//! The agent Tool answers an install or update that changes its version with `status: swapping`
//! and an `install_id`; the swap runs after the answer. The job then waits for the heartbeat that
//! reports that swap's outcome ([`wait_for_swap`], `dev/agent-tool-contract.md`).
//!
//! Jobs read the current Tool or repository and keep the node lock through result recording.
//! Repository logins come from the encrypted column and are sealed for the node.
//! A Hub restart fails these short Operations, which callers may retry.

use crate::operations::JobError;

use std::time::Duration;

use chrono::Utc;
use orbit_proto::{BusyReason, InstallOutcome, action, state::AgentState};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{JobResult, db_err, load_step, record_step, send_action, send_order, step_order_id};
use crate::{
    AppState,
    db::{
        self,
        tools::{self as tdb, Intent, Tool},
    },
    locks::Key,
};
use orbit_hub_core::release_assets::{
    AssetOrigin, DARWIN_APP_BUNDLE_SOURCE, DARWIN_ASSET_NOT_READY, Platform, VerifiedDarwinPin,
};

pub use orbit_hub_core::operations::kinds::tools::APT_REPOSITORY_ADD;
pub use orbit_hub_core::operations::kinds::tools::APT_REPOSITORY_REMOVE;
pub use orbit_hub_core::operations::kinds::tools::CONVERGE;
pub use orbit_hub_core::operations::kinds::tools::INSTALL;
pub use orbit_hub_core::operations::kinds::tools::REMOVE;
pub use orbit_hub_core::operations::kinds::tools::UPDATE;

/// How long a job waits for the heartbeat that reports an agent swap: forward agent + managed
/// proxy checks (up to 35 s + 17 s), rollback checks (up to 17 s + 35 s), and a heartbeat
/// interval plus margin.
pub const SWAP_WAIT: Duration = Duration::from_secs(120);

/// Fails with `tool.node_offline` unless the node is known and online.
async fn require_online(state: &AppState, node: &str) -> Result<(), JobError> {
    super::require_online(state, node)
        .await
        .map_err(|e| JobError::coded("tool.node_offline", format_args!("{e}")))
}

/// The Tool record uses its manager failure code for errors outside the Tool domain.
fn error_code(error: &JobError) -> &str {
    let code = error.code();
    if code.starts_with("tool.") || code == "operation.timed_out" {
        code
    } else {
        "tool.manager_failed"
    }
}

/// The input an agent action takes for `tool`: the Tool, its repository with the login, the
/// repository's owned packages, and a release pin. `removing` leaves the Tool out of its
/// repository's packages; a write keeps it in.
pub async fn input(tool: &Tool, removing: bool) -> Result<Value, String> {
    let repo_id = if removing {
        tool.rollback_intent()
            .map_or(tool.apt_repository_id, |intent| intent.apt_repository_id)
    } else {
        tool.apt_repository_id
    };
    let (repository, mut packages) = match repo_id {
        Some(id) => {
            let repo = tdb::get_repository(id)
                .await
                .map_err(db_err)?
                .ok_or("the Tool's apt repository is gone")?;
            let packages = tdb::repository_packages(id, Some(tool.id))
                .await
                .map_err(db_err)?;
            (Some(repo.agent_input()), packages)
        }
        None => (None, Vec::new()),
    };
    if repository.is_some() && !removing {
        packages.push(tool.package.clone());
        packages.sort();
    }
    let mut out = json!({
        "id": tool.id,
        "manager": tool.manager,
        "package": tool.package,
        "desired_version": tool.desired_version,
        "version_constraint": tool.version_constraint,
        "package_owned": tool.owned,
        "repository": repository,
        "repository_packages": packages,
        "processes": tdb::dependent_processes(tool.id)
            .await
            .map_err(db_err)?
            .into_iter()
            .collect::<Vec<_>>(),
    });
    if let Some(release) = &tool.release {
        let release = if tool.is_core() && !removing {
            orbit_hub_core::release_assets::for_order(release, &tool.node)
                .map_err(|error| error.to_string())?
        } else {
            release.clone()
        };
        out["release"] = json!(release);
    }
    Ok(out)
}

/// Whether the Mac postponed this Tool until its Orbit user logs in. It wrote nothing, so the record stays as it was.
pub fn waits_for_login(result: &Value) -> bool {
    result["status"] == "waiting"
}

/// Includes the last confirmed repository so a write can move the package's apt pin, and whether the Tool is there only
/// for the Mac's Simulators.
async fn write_input(tool: &Tool) -> Result<Value, String> {
    let mut params = input(tool, false).await?;
    if tool.for_devices {
        params["devices"] = json!(true);
    }
    if let Some(previous) = tool.rollback_intent()
        && previous.apt_repository_id != tool.apt_repository_id
    {
        params["repository_changed"] = json!(true);
        if let Some(id) = previous.apt_repository_id
            && let Some(repository) = tdb::get_repository(id).await.map_err(db_err)?
        {
            params["previous_repository"] = json!({
                "repository": repository.agent_input(),
                "packages": tdb::repository_packages(id, Some(tool.id)).await.map_err(db_err)?,
            });
        }
    }
    Ok(params)
}

async fn load(id: i64) -> Result<Tool, String> {
    tdb::get(id)
        .await
        .map_err(db_err)?
        .ok_or_else(|| format!("tool {id} was removed"))
}

/// Update intent deferred while a `tool.update` Operation waits in Hub FIFO behind earlier work
/// on the node, so rollout pins and `updating` status are never written before ownership is
/// acquired. Non-secret only (URL, SHA-256, source, version, repository id, pin flag).
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct DeferredUpdate {
    pub tool_id: i64,
    pub desired: Option<String>,
    pub repository_id: Option<i64>,
    pub release: Option<tdb::Release>,
    pub pinned: Option<bool>,
}

/// Applies `update` after the `tool.update` Operation has acquired exclusive Hub FIFO ownership
/// of its node, revalidating fresh Tool and repository state before mutating pins or status.
pub async fn apply_deferred_update(update: &DeferredUpdate) -> Result<Tool, JobError> {
    let tool = db::transaction(async |_| {
        let Some(tool) = tdb::get(update.tool_id).await? else {
            return Ok(Err(JobError::from(format!(
                "tool {} was removed",
                update.tool_id
            ))));
        };
        let valid_state = match tool.status.as_str() {
            "installed" => tool.owned,
            "failed" if tool.is_core() => true,
            "failed" => tool.owned && tool.failed_operation.as_deref() == Some("update"),
            _ => false,
        };
        if !valid_state {
            return Ok(Err(JobError::coded(
                "tool.state_invalid",
                format!(
                    "tool {} is {} and cannot update in this state",
                    tool.id, tool.status
                ),
            )));
        }
        if let Some(repo_id) = update.repository_id {
            let Some(repo) = tdb::get_repository(repo_id).await? else {
                return Ok(Err(JobError::coded(
                    "tool.repository_not_ready",
                    format!("apt repository {repo_id} was removed before update started"),
                )));
            };
            if repo.status != "ready" {
                return Ok(Err(JobError::coded(
                    "tool.repository_not_ready",
                    format!("apt repository {} is {}", repo.name, repo.status),
                )));
            }
        }
        if let Some(pinned) = update.pinned {
            tdb::set_pinned(tool.id, pinned).await?;
        }
        tdb::set_for_devices(tool.id, false).await?;
        tdb::set_intent(
            tool.id,
            update.desired.as_deref(),
            update.repository_id,
            update.release.as_ref(),
            "updating",
            Utc::now(),
        )
        .await?;
        let Some(updated) = tdb::get(tool.id).await? else {
            return Ok(Err(JobError::from(format!(
                "tool {} was removed",
                update.tool_id
            ))));
        };
        Ok(Ok(updated))
    })
    .await
    .map_err(db_err)??;
    Ok(tool)
}

/// Records `tool`'s `tool.update` Operation in Hub FIFO order inside the caller's transaction.
/// When the node is immediately free (`Status::Running`), applies `pinned` and `set_intent` right
/// inside the transaction; when earlier work holds the node (`Status::Queued`), leaves the Tool's
/// stored pin and status untouched until exclusive ownership is acquired, and when
/// `persist_deferred` is true persists the non-secret [`DeferredUpdate`] in `operations.params` so
/// a queued manual agent update resumes in its original FIFO place across a Hub restart.
pub async fn record_update(
    tool: &Tool,
    desired: Option<&str>,
    repository: Option<(i64, &str)>,
    release: Option<&tdb::Release>,
    pinned: Option<bool>,
    persist_deferred: bool,
) -> crate::db::Result<crate::db::Operation> {
    let mut input = json!({"tool_id": tool.id, "manager": tool.manager, "package": tool.package,
        "desired_version": desired, "repository": repository.map(|(_, name)| name),
        "previous": tool.rollback_intent()});
    let mut op = crate::operations::record(&tool.node, UPDATE, input.clone()).await?;
    if op.status == crate::db::Status::Running {
        if let Some(pinned) = pinned {
            tdb::set_pinned(tool.id, pinned).await?;
        }
        tdb::set_intent(
            tool.id,
            desired,
            repository.map(|(id, _)| id),
            release,
            "updating",
            Utc::now(),
        )
        .await?;
        tdb::set_for_devices(tool.id, false).await?;
    } else if persist_deferred {
        let deferred = DeferredUpdate {
            tool_id: tool.id,
            desired: desired.map(str::to_owned),
            repository_id: repository.map(|(id, _)| id),
            release: release.cloned(),
            pinned,
        };
        input["deferred_update"] = json!(deferred);
        db::sql("UPDATE operations SET params = ?2 WHERE id = ?1")?
            .bind(op.id.to_string())
            .bind(input.to_string())
            .update()
            .await?;
        op.input = input;
    }
    Ok(op)
}

/// Runs a `tool.update` whose pin/intent mutation was deferred while waiting in Hub FIFO.
pub async fn write_deferred_update(
    state: AppState,
    update: DeferredUpdate,
    held: Vec<Key>,
) -> JobResult {
    let tool = apply_deferred_update(&update).await?;
    write_held(&state, &tool, "update", &held).await
}

/// tool.install and tool.update: sends the Tool and records the answer. `held` are the keys of the claim the
/// Operation holds ([`crate::operations::run_held`]); they include the node.
/// When a Process check rolls the Tool back, restore its confirmed intent.
pub async fn write(state: AppState, id: i64, verb: &'static str, held: Vec<Key>) -> JobResult {
    let tool = load(id).await?;
    write_held(&state, &tool, verb, &held).await
}

fn is_lower_hex(value: &str, len: usize) -> bool {
    value.len() == len
        && value
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Validates a macOS `agent` (`orbit-agent`) Tool pin: requires a 40-char commit SHA,
/// `source = "orbit-agent"`, no `unit`, configured Hub `AssetOrigin` with the exact
/// `darwin-arm64` download URL for that commit, and a confirmed retained signed Darwin Agent
/// match via `Hooks::verify_darwin_agent_pin`.
pub(crate) async fn verify_darwin_pin(
    state: &AppState,
    desired_version: Option<&str>,
    release: Option<&tdb::Release>,
) -> crate::api::ApiResult<VerifiedDarwinPin> {
    let invalid = |message: &'static str| {
        crate::api::ApiError::new(
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            "tool.release_invalid",
            message,
        )
    };
    let (Some(version), Some(release)) = (desired_version, release) else {
        return Err(invalid(
            "the macOS agent Tool needs a 40-character desired_version and a signed Hub release pin",
        ));
    };
    if !is_lower_hex(version, 40) {
        return Err(invalid(
            "macOS agent desired_version must be a 40-character lowercase Git commit SHA",
        ));
    }
    if release.source != tdb::AGENT_PACKAGE && release.source != DARWIN_APP_BUNDLE_SOURCE {
        return Err(invalid(
            "macOS agent release.source must be orbit-agent or Orbit Agent.app/Contents/MacOS/orbit-agent",
        ));
    }
    if release.unit.is_some() {
        return Err(invalid("macOS agent release.unit must be omitted"));
    }
    if !is_lower_hex(&release.sha256, 64) {
        return Err(invalid(
            "macOS agent release.sha256 must be 64 lowercase hex characters",
        ));
    }
    let origin = AssetOrigin::configured().ok_or_else(|| {
        crate::api::ApiError::new(
            axum::http::StatusCode::SERVICE_UNAVAILABLE,
            "hub.agent_assets_disabled",
            "The Hub has no HTTPS release origin.",
        )
    })?;
    let release = &origin.current_pin(release);
    let expected_url = origin
        .pin(version, Platform::DarwinArm64, release.sha256.clone())
        .url;
    if release.url != expected_url {
        return Err(invalid(
            "macOS agent release.url must be the Hub darwin-arm64 agent-asset download pin for desired_version",
        ));
    }
    let Some(verify) = state.hooks.verify_darwin_agent_pin else {
        return Err(crate::api::ApiError::conflict(
            DARWIN_ASSET_NOT_READY,
            "Verified retained signed macOS agent verification is unavailable.",
        )
        .with_details(json!({
            "platform": Platform::DarwinArm64.as_str(),
            "reason": "unconfigured",
            "retryable": false,
        })));
    };
    let verified = verify(state, version, release).await?;
    if verified.commit != version || verified.release != *release {
        return Err(invalid(
            "macOS agent pin does not match the verified retained signed archive",
        ));
    }
    Ok(verified)
}

/// Validates a Linux core `orbit-agent` Tool pin against the target node's Linux architecture.
///
/// External release URLs without a conflicting manifest stay allowed; any Hub agent-asset pin or
/// manifest platform must match [`Platform::for_node`] so an `x86_64` build is never delivered to
/// an ARM64 node or vice versa.
pub(crate) fn verify_linux_agent_pin(
    node: &db::Node,
    release: Option<&tdb::Release>,
) -> crate::api::ApiResult<()> {
    if node.platform != "linux" {
        return Ok(());
    }
    let Some(expected) = Platform::for_node(node) else {
        return Ok(());
    };
    let Some(release) = release else {
        return Ok(());
    };
    let invalid = |message: String| {
        crate::api::ApiError::new(
            axum::http::StatusCode::UNPROCESSABLE_ENTITY,
            "tool.release_invalid",
            message,
        )
    };
    if let Some((_, pin_platform)) = orbit_hub_core::release_assets::own_pin_target(&release.url)
        && pin_platform != expected
    {
        return Err(invalid(format!(
            "Linux agent release.url targets {}, but node {} requires {}",
            pin_platform.as_str(),
            node.name,
            expected.as_str(),
        )));
    }
    if let Some(manifest) = release.manifest.as_deref()
        && manifest.platform != expected.as_str()
    {
        return Err(invalid(format!(
            "Linux agent release.manifest.platform is {}, but node {} requires {}",
            manifest.platform,
            node.name,
            expected.as_str(),
        )));
    }
    Ok(())
}

/// Re-verifies a core agent Tool pin at dispatch: on Linux enforces architecture compatibility
/// for Hub agent-asset pins and manifests; on macOS fails closed on missing `AssetOrigin`,
/// stored legacy/external pins, or missing/corrupt/unverified retained signed archives.
async fn verify_agent_dispatch(
    state: &AppState,
    tool: &Tool,
) -> Result<Option<VerifiedDarwinPin>, JobError> {
    if !tool.is_core() {
        return Ok(None);
    }
    let Some(node) = db::get_node(&tool.node).await.map_err(db_err)? else {
        return Ok(None);
    };
    if node.platform == "linux" {
        verify_linux_agent_pin(&node, tool.release.as_ref())
            .map_err(|error| JobError::coded(error.code, error.message))?;
        return Ok(None);
    }
    if node.platform != "macos" {
        return Ok(None);
    }
    let verified = verify_darwin_pin(
        state,
        tool.desired_version.as_deref(),
        tool.release.as_ref(),
    )
    .await
    .map_err(|error| JobError::coded(error.code, error.message))?;
    if verified.is_app_bundle() {
        let running_commit = state
            .presence
            .online_agent(&tool.node)
            .and_then(|agent| agent.runtime_version)
            .filter(|v| is_lower_hex(v, 40));
        let Some(running_commit) = running_commit else {
            return Err(JobError::coded(
                "tool.darwin_app_bundle_unsupported",
                format!(
                    "refusing to deliver Orbit Agent.app (.zip) to macOS node {:?}: node is not reporting a valid 40-character running orbit-agent commit; upgrade to a legacy .tar.gz build at or after 858c68838f4bf2175925e2e641bcad634fed10cd first",
                    tool.node
                ),
            ));
        };
        let Some(check_capable) = state.hooks.verify_darwin_app_bundle_capable else {
            return Err(JobError::coded(
                "tool.darwin_app_bundle_unsupported",
                format!(
                    "refusing to deliver Orbit Agent.app (.zip) to macOS node {:?}: app-bundle capability ancestry verification hook is unavailable",
                    tool.node
                ),
            ));
        };
        check_capable(state, &tool.node, &running_commit)
            .await
            .map_err(|error| JobError::coded(error.code, error.message))?;
    }
    Ok(Some(verified))
}

/// Runs the normal Tool write while the calling Operation holds the node across multiple phases.
pub async fn write_held(
    state: &AppState,
    tool: &Tool,
    verb: &'static str,
    held: &[Key],
) -> JobResult {
    let node = db::node_ids::require(&tool.node).await.map_err(db_err)?;
    if !held.contains(&Key::node(node)) {
        return Err("tool write requires its node lock".into());
    }
    let kind = if verb == "install" {
        action::TOOL_INSTALL
    } else {
        action::TOOL_UPDATE
    };
    let mut verified_darwin = None;
    let res = match verify_agent_dispatch(state, tool).await {
        Ok(verified) => {
            verified_darwin = verified;
            match require_online(state, &tool.node).await {
                Ok(()) => match write_input(tool).await {
                    Ok(params) => send_action(state, &tool.node, kind, params).await,
                    Err(e) => Err(e.into()),
                },
                Err(e) => Err(e),
            }
        }
        Err(e) => Err(e),
    };
    let res = match res {
        Ok(out) if tool.for_devices && waits_for_login(&out) => return Ok(out),
        Ok(out) => settle_write(state, tool, out, verified_darwin.as_ref())
            .await
            .map_err(|failed| failed.error),
        Err(e) => Err(e),
    };
    record_write(tool, verb, tool.rollback_intent().as_ref(), &res).await?;
    res
}

/// The agent's answer when a Process failed its check on the new version and the previous one runs
/// again.
pub const ROLLED_BACK: &str = "tool.upgrade_rolled_back";

/// The code of an agent swap that did not start because the node was busy.
pub const AGENT_UPDATE_BUSY: &str = "tool.agent_update_busy";

/// A Tool write that failed, with what kept an agent swap from starting when the agent's swap
/// record names it.
#[derive(Debug)]
struct Failed {
    error: JobError,
    busy_reason: Option<BusyReason>,
}

impl From<JobError> for Failed {
    fn from(error: JobError) -> Self {
        Self {
            error,
            busy_reason: None,
        }
    }
}

/// Checks the agent's release receipt and, for a swap, waits for the terminal heartbeat.
async fn settle_write(
    state: &AppState,
    tool: &Tool,
    mut out: Value,
    verified_darwin: Option<&VerifiedDarwinPin>,
) -> Result<Value, Failed> {
    if !tool.is_core() {
        return Ok(out);
    }
    let (Some(version), Some(release)) = (tool.desired_version.as_deref(), tool.release.as_ref())
    else {
        return Err(JobError::coded("tool.release_invalid", "the agent Tool has no pin").into());
    };
    if out["source_sha256"].as_str() != Some(release.sha256.as_str()) {
        return Err(unconfirmed("the receipt does not confirm the pinned release digest").into());
    }
    if out["status"] == "swapping" {
        let id = out["install_id"]
            .as_str()
            .and_then(|s| Uuid::parse_str(s).ok())
            .ok_or_else(|| unconfirmed("the swap answer has no install_id"))?;
        let digest = wait_for_swap(state, &tool.node, id, version).await?;
        out["status"] = json!("installed");
        out["installed_version"] = json!(version);
        out["binary_sha256"] = json!(digest);
    } else if out["status"] != "installed"
        || out["outcome"] != "unchanged"
        || out["installed_version"].as_str() != Some(version)
    {
        return Err(unconfirmed("the receipt does not confirm the pinned version").into());
    }
    let digest = binary_digest(out["binary_sha256"].as_str())?;
    if let Some(verified) = verified_darwin
        && (digest == release.sha256 || digest != verified.binary_sha256)
    {
        return Err(JobError::coded(
            "tool.agent_runtime_drift",
            "the running macOS agent binary digest does not match the verified signed release",
        )
        .into());
    }
    if tool
        .confirmed_agent_binary()
        .is_some_and(|expected| expected != digest)
    {
        return Err(JobError::coded(
            "tool.agent_runtime_drift",
            "the running agent binary differs from the confirmed release",
        )
        .into());
    }
    Ok(out)
}

fn unconfirmed(detail: &str) -> JobError {
    JobError::coded("tool.agent_swap_unconfirmed", detail)
}

fn binary_digest(digest: Option<&str>) -> Result<&str, JobError> {
    digest
        .filter(|s| {
            s.len() == 64
                && s.bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
        .ok_or_else(|| unconfirmed("the agent did not report its binary digest"))
}

/// Waits for the heartbeat that reports swap `id` on `node`, then judges it ([`swap_outcome`]). It wakes on each change
/// of the presence view.
async fn wait_for_swap(
    state: &AppState,
    node: &str,
    id: Uuid,
    version: &str,
) -> Result<String, Failed> {
    let deadline = tokio::time::Instant::now() + SWAP_WAIT;
    let mut changes = state.presence.changes();
    loop {
        changes.mark_unchanged();
        if let Some(agent) = state.presence.online_agent(node)
            && let Some(outcome) = swap_outcome(&agent, id, version)
        {
            if agent
                .install
                .as_ref()
                .is_some_and(|install| install.outcome == InstallOutcome::RollbackFailed)
            {
                tracing::error!(node, %id, version, "agent rollback failed; check the node");
            }
            return outcome.map(str::to_owned);
        }
        if tokio::time::timeout_at(deadline, changes.changed())
            .await
            .is_err()
        {
            tracing::error!(node, %id, version, "agent swap unconfirmed; check the node");
            return Err(JobError::coded(
                "tool.agent_swap_unconfirmed",
                format_args!(
                    "no heartbeat reported swap {id} within {}s; check the node",
                    SWAP_WAIT.as_secs()
                ),
            )
            .into());
        }
    }
}

/// What a node's agent state says about swap `id`: `None` while it does not report the swap's end. A busy
/// refusal keeps the record's structured `busy_reason`.
fn swap_outcome<'a>(
    agent: &'a AgentState,
    id: Uuid,
    version: &str,
) -> Option<Result<&'a str, Failed>> {
    let install = agent
        .install
        .as_ref()
        .filter(|i| i.id == id && i.version == version)?;
    match install.outcome {
        InstallOutcome::Swapping => None,
        InstallOutcome::Installed if agent.runtime_version.as_deref() == Some(version) => {
            Some(binary_digest(agent.sha256.as_deref()).map_err(Failed::from))
        }
        InstallOutcome::Installed => Some(Err(Failed::from(JobError::coded(
            "tool.agent_runtime_drift",
            format_args!(
                "the swap reported installed, but the agent runs {}",
                agent
                    .runtime_version
                    .as_deref()
                    .unwrap_or("outside the agent folder")
            ),
        )))),
        InstallOutcome::RolledBack | InstallOutcome::RollbackFailed => {
            let detail = install.error.as_deref().unwrap_or("the agent swap failed");
            let (embedded_code, message) = detail
                .split_once(": ")
                .filter(|(code, _)| code.starts_with("tool."))
                .map_or((None, detail), |(code, message)| (Some(code), message));
            let code = install.error_code.as_deref().or(embedded_code).unwrap_or(
                if install.outcome == InstallOutcome::RolledBack {
                    "tool.agent_health_check_failed"
                } else {
                    "tool.agent_rollback_failed"
                },
            );
            Some(Err(Failed {
                error: JobError::coded(code, message),
                busy_reason: install.busy_reason.filter(|_| code == AGENT_UPDATE_BUSY),
            }))
        }
    }
}

/// Records a write's result and restores the confirmed intent when the package was rolled back.
async fn record_write(
    tool: &Tool,
    verb: &str,
    previous: Option<&Intent>,
    res: &JobResult,
) -> Result<(), String> {
    let now = Utc::now();
    match (res, previous) {
        (Err(e), Some(before)) if error_code(e) == ROLLED_BACK => {
            tdb::restore(tool.id, before, ROLLED_BACK, now).await
        }
        (Ok(out), _) => {
            tdb::set_installed(
                tool.id,
                out["installed_version"].as_str(),
                tool.is_core()
                    .then(|| out["binary_sha256"].as_str())
                    .flatten(),
                now,
            )
            .await
        }
        (Err(e), _) => tdb::set_failed(tool.id, verb, error_code(e), now).await,
    }
    .map_err(db_err)
}

/// tool.remove: the agent removes an owned package (an unowned one only changes its repository's
/// preference); then the record goes. On failure the Tool stays, `failed` with `remove`.
/// The calling Operation holds the node ([`crate::operations::run_held`]).
pub async fn remove(state: AppState, id: i64) -> JobResult {
    let tool = load(id).await?;
    if tool.is_core() {
        return Err(JobError::coded(
            "tool.core",
            "the agent Tool cannot be removed",
        ));
    }
    let res = match require_online(&state, &tool.node).await {
        Ok(()) => match input(&tool, true).await {
            Ok(params) => send_action(&state, &tool.node, action::TOOL_REMOVE, params).await,
            Err(e) => Err(e.into()),
        },
        Err(e) => Err(e),
    };
    match &res {
        Ok(_) => tdb::delete(id).await,
        Err(e) => tdb::set_failed(id, "remove", error_code(e), Utc::now()).await,
    }
    .map_err(db_err)?;
    res
}

/// The `tool.converge` params for `tools`: each Tool's input, and the repositories they come from
/// first.
pub async fn converge_params(tools: &[Tool]) -> Result<Value, String> {
    let mut inputs = Vec::new();
    let mut repositories: Vec<Value> = Vec::new();
    for tool in tools {
        let input = write_input(tool).await?;
        if let Some(id) = tool.apt_repository_id
            && !repositories.iter().any(|r| r["id"] == json!(id))
        {
            repositories.push(json!({
                "id": id,
                "repository": input["repository"],
                "packages": tdb::repository_packages(id, None).await.map_err(db_err)?,
            }));
        }
        inputs.push(input);
    }
    for r in &mut repositories {
        r.as_object_mut().map(|o| o.remove("id"));
    }
    Ok(json!({"repositories": repositories, "tools": inputs}))
}

/// What a Mac converge does about the Tools its devices run on ([`claim_device_tools`]).
#[derive(Debug, Default)]
pub struct DeviceTools {
    /// The Tools to send now, in install order.
    pub send: Vec<Tool>,
    /// Another caller's open Operation writes one of them. Converge again once it ended.
    pub waiting: bool,
}

/// Records the Tools a Mac's devices run on ([`orbit_proto::tool_pins::DEVICE_TOOLS`]) at the pins this Hub wants, and
/// answers the ones to send now, in install order: none once Simulators are off, whatever the converge planned. Call it
/// right before the order, so a switch turned off meanwhile starts no install and leaves none pending. A Tool the Mac
/// already holds at its version is adopted, never sent: an unpinned order would upgrade the Node its owner installed.
/// `report` is the Mac's own report, since a converge receipt lists no packages. `full` sends every one. The calling
/// Operation holds the node.
///
/// A Tool another caller's open Operation writes is left to it: its record holds what that caller asked for, and the
/// queued job reads it when it runs. The answer then says so ([`DeviceTools::waiting`]), and a later converge restores the
/// pin. While that Tool is a missing Node, the npm Tools wait for it too.
///
/// The Operation keeps which records it made pending ([`DeviceClaim`]). Only those are cleaned up when a Hub restart
/// interrupted it and Simulators are off by the time it resumes. A record another caller's queued Operation wrote stays.
pub async fn claim_device_tools(
    node: &str,
    report: Option<&orbit_proto::state::NodeState>,
    full: bool,
) -> Result<DeviceTools, String> {
    db::transaction(async |_| {
        let records = tdb::list(node).await?;
        let recorded = |wanted: &orbit_proto::tool_pins::DeviceTool| {
            records
                .iter()
                .find(|t| t.manager == wanted.manager && t.package == wanted.package)
        };
        let now = Utc::now();
        let step_error = |error: String| laravel::Error::msg(error);
        let offers = db::get_node(node)
            .await?
            .is_some_and(|n| n.settings.offers_devices());
        if !offers {
            let claim = load_step(STEP_DEVICE_TOOLS).await.map_err(step_error)?;
            if let Some(claim) = claim.and_then(|c| serde_json::from_value(c).ok()) {
                release_device_tools(&claim, &records, now).await?;
            }
            return Ok(DeviceTools::default());
        }
        let mut out = DeviceTools::default();
        let mut claim = DeviceClaim::default();
        for wanted in &orbit_proto::tool_pins::DEVICE_TOOLS {
            let installed = crate::converge::device_tool_version(wanted, &records, report);
            if let Some(t) = recorded(wanted)
                && db::has_open_tool_operation(t.id).await?
            {
                out.waiting = true;
                if wanted.manager == "brew" && installed.is_none() {
                    break;
                }
                continue;
            }
            if let Some(t) = recorded(wanted)
                && t.is_removing()
            {
                // Its owner gave it up: from here on only the devices want it.
                tdb::set_for_devices(t.id, true).await?;
            }
            let id = match (recorded(wanted), installed.as_deref()) {
                (Some(t), Some(version)) => {
                    if !crate::converge::device_tool_recorded(wanted, t)
                        || t.installed_version.as_deref() != Some(version)
                    {
                        tdb::adopt(t.id, wanted.version, None, version, now).await?;
                    }
                    t.id
                }
                (Some(t), None) => {
                    if t.desired_version.as_deref() != wanted.version || t.is_removing() {
                        let status = if t.owned { "updating" } else { "installing" };
                        tdb::set_intent(t.id, wanted.version, None, None, status, now).await?;
                    }
                    t.id
                }
                (None, version) => {
                    let status = if version.is_some() {
                        "installed"
                    } else {
                        "installing"
                    };
                    let id = tdb::insert(
                        &tdb::NewTool {
                            node,
                            manager: wanted.manager,
                            package: wanted.package,
                            desired_version: wanted.version,
                            version_constraint: None,
                            apt_repository_id: None,
                            release: None,
                            status,
                            installed_version: version,
                            owned: version.is_some(),
                        },
                        now,
                    )
                    .await?
                    .id;
                    tdb::set_for_devices(id, true).await?;
                    id
                }
            };
            // Nightly maintenance would move a package past the version this Hub works with.
            if wanted.version.is_some() && !recorded(wanted).is_some_and(|t| t.pinned) {
                tdb::set_pinned(id, true).await?;
            }
            if full || installed.is_none() {
                match recorded(wanted) {
                    None => claim.added.push(id),
                    // Pending with no open Operation: not this converge's to take back.
                    Some(t) if is_pending(t) => {}
                    Some(_) => claim.changed.push(id),
                }
                out.send.extend(tdb::get(id).await?);
            }
        }
        // A resumed Operation keeps its first claim: the records were pending when it looked again.
        record_step(STEP_DEVICE_TOOLS, &json!(claim))
            .await
            .map_err(step_error)?;
        Ok(out)
    })
    .await
    .map_err(db_err)
}

/// The step that keeps a Mac converge's [`DeviceClaim`].
const STEP_DEVICE_TOOLS: &str = "device-tools";

/// The Tool records one converge made pending, by id.
#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
struct DeviceClaim {
    /// Recorded by the converge.
    added: Vec<i64>,
    /// Recorded before, and not pending then.
    changed: Vec<i64>,
}

fn is_pending(tool: &Tool) -> bool {
    matches!(tool.status.as_str(), "installing" | "updating")
}

/// Puts the Tools `waiting` back as they were before this Operation: what its claim made pending, or without a claim the
/// status each had when it was sent.
async fn release_waiting_tools(node: &str, waiting: &[&Tool]) -> Result<(), String> {
    let claim = load_step(STEP_DEVICE_TOOLS).await?;
    let claim = claim.and_then(|c| serde_json::from_value(c).ok());
    let now = Utc::now();
    db::transaction(async |_| {
        let Some(claim) = &claim else {
            for tool in waiting {
                tdb::set_status(tool.id, &tool.status, now).await?;
            }
            return Ok(());
        };
        let mut records = tdb::list(node).await?;
        records.retain(|t| waiting.iter().any(|w| w.id == t.id));
        release_device_tools(claim, &records, now).await
    })
    .await
    .map_err(db_err)
}

/// Ends the writes of an interrupted `claim` that are still pending: a Tool goes back to what was installed before, and a
/// record the claim added goes. A Mac that did install one is adopted from its report the next time.
async fn release_device_tools(
    claim: &DeviceClaim,
    records: &[Tool],
    now: chrono::DateTime<Utc>,
) -> db::Result<()> {
    for tool in records.iter().filter(|t| is_pending(t)) {
        if claim.added.contains(&tool.id) {
            tdb::delete(tool.id).await?;
        } else if claim.changed.contains(&tool.id) {
            match &tool.confirmed_intent {
                Some(Intent {
                    desired_version,
                    apt_repository_id,
                    installed_version: Some(version),
                    ..
                }) => {
                    tdb::adopt(
                        tool.id,
                        desired_version.as_deref(),
                        *apt_repository_id,
                        version,
                        now,
                    )
                    .await?;
                }
                // It never was installed: it failed before the claim, and it still did.
                _ => tdb::set_failed(tool.id, "install", "tool.manager_failed", now).await?,
            }
        }
    }
    Ok(())
}

/// Sends `tool.converge` for `tools` on `node` as order `order`, records each Tool's result and waits for an agent
/// swap. Fails when any Tool failed.
pub async fn converge_tools(
    state: &AppState,
    node: &str,
    tools: &[Tool],
    order: String,
) -> JobResult {
    send_converge(state, node, tools, order, false).await
}

/// As [`converge_tools`], for the Tools [`claim_device_tools`] answered. The Mac writes them only while its Orbit user
/// owns the console. It answers `waiting` for the others and installs them itself after the login, so they keep no
/// pending record: a converge adopts them once the Mac reports its devices.
pub async fn converge_device_tools(
    state: &AppState,
    node: &str,
    tools: &[Tool],
    order: String,
) -> JobResult {
    send_converge(state, node, tools, order, true).await
}

async fn send_converge(
    state: &AppState,
    node: &str,
    tools: &[Tool],
    order: String,
    devices: bool,
) -> JobResult {
    if tools.is_empty() {
        return Ok(json!({"repositories": [], "tools": [], "changed": 0}));
    }
    let core = tools.iter().find(|t| t.is_core());
    let verified_darwin = match core {
        Some(tool) => match verify_agent_dispatch(state, tool).await {
            Ok(verified) => verified,
            Err(e) => {
                tdb::set_failed(tool.id, verb_of(tool), error_code(&e), Utc::now())
                    .await
                    .map_err(db_err)?;
                return Err(e);
            }
        },
        None => None,
    };
    let mut params = converge_params(tools).await?;
    if devices {
        for tool in params["tools"].as_array_mut().into_iter().flatten() {
            tool["devices"] = json!(true);
        }
    }
    for t in tools {
        tdb::set_status(
            t.id,
            if t.status == "installing" {
                "installing"
            } else {
                "updating"
            },
            Utc::now(),
        )
        .await
        .map_err(db_err)?;
    }
    let sent = send_order(state, node, action::TOOL_CONVERGE, params, order).await;
    let mut out = match sent {
        Ok(out) => out,
        Err(e) => {
            for t in tools {
                tdb::set_failed(t.id, verb_of(t), error_code(&e), Utc::now())
                    .await
                    .map_err(db_err)?;
            }
            return Err(e);
        }
    };
    let mut failures = Vec::new();
    let mut waiting = Vec::new();
    let mut core_result = None;
    if let Some(repositories) = out["repositories"].as_array() {
        record_repository_outcomes(node, repositories, &mut failures).await?;
    }
    if let Some(results) = out["tools"].as_array_mut() {
        for result in results.iter_mut() {
            let Some(tool) = tools.iter().find(|t| result["id"] == json!(t.id)) else {
                continue;
            };
            if (devices || tool.for_devices) && waits_for_login(result) {
                waiting.push(tool);
                continue;
            }
            let (settled, busy_reason) = if result["status"] == "failed" {
                (
                    Err(JobError::coded(
                        result["error_code"]
                            .as_str()
                            .unwrap_or("tool.manager_failed"),
                        result["error"].as_str().unwrap_or("failed"),
                    )),
                    None,
                )
            } else {
                match settle_write(
                    state,
                    tool,
                    result.clone(),
                    tool.is_core().then_some(verified_darwin.as_ref()).flatten(),
                )
                .await
                {
                    Ok(out) => (Ok(out), None),
                    Err(failed) => (Err(failed.error), failed.busy_reason),
                }
            };
            match &settled {
                Ok(v) => *result = v.clone(),
                Err(e) => {
                    result["status"] = json!("failed");
                    result["error_code"] = json!(error_code(e));
                    if let Some(reason) = busy_reason {
                        result["busy_reason"] = json!(reason);
                    }
                    failures.push(format!("tool {}/{}: {e}", tool.manager, tool.package));
                }
            }
            record_write(
                tool,
                verb_of(tool),
                tool.rollback_intent().as_ref(),
                &settled,
            )
            .await?;
            if tool.is_core() {
                core_result = Some((settled, busy_reason));
            }
        }
    }
    if !waiting.is_empty() {
        release_waiting_tools(node, &waiting).await?;
    }
    if let Some(tool) = core {
        match core_result {
            Some((Ok(_), _)) => {}
            Some((Err(e), busy_reason)) => {
                // The agent Tool's code leads, so the busy cause counts only when nothing else failed.
                let sole = busy_reason.filter(|_| failures.len() == 1);
                return Err(e
                    .map_message(|_| failures.join("; "))
                    .with_details(json!({"tools": out, "busy_reason": sole})));
            }
            None => {
                let e = unconfirmed("the converge receipt omitted the agent Tool");
                tdb::set_failed(tool.id, verb_of(tool), error_code(&e), Utc::now())
                    .await
                    .map_err(db_err)?;
                return Err(e.with_details(json!({"tools": out, "busy_reason": null})));
            }
        }
    }
    if failures.is_empty() {
        Ok(out)
    } else {
        Err(JobError::coded("tool.converge_failed", failures.join("; "))
            .with_details(json!({"tools": out, "busy_reason": null})))
    }
}

/// Records each apt repository outcome from `tool.converge`, ported from Orbit's
/// `AptRepositoryOutcomes::record`: `ready` clears any prior failure, `removed` deletes an unused
/// record (or marks it failed if Tools still reference it), and `failed` records the error code
/// and fails the converge.
async fn record_repository_outcomes(
    node: &str,
    repositories: &[Value],
    failures: &mut Vec<String>,
) -> Result<(), String> {
    let now = Utc::now();
    for outcome in repositories {
        let Some(name) = outcome["name"].as_str() else {
            continue;
        };
        let Some(repo) = tdb::find_repository(node, name).await.map_err(db_err)? else {
            continue;
        };
        match outcome["status"].as_str().unwrap_or("failed") {
            "ready" => {
                tdb::set_repository_status(repo.id, "ready", None, now)
                    .await
                    .map_err(db_err)?;
            }
            "removed" => {
                if repo.tool_count > 0 {
                    tdb::set_repository_status(
                        repo.id,
                        "failed",
                        Some("tool.repository_remove_failed"),
                        now,
                    )
                    .await
                    .map_err(db_err)?;
                    failures.push(format!(
                        "apt repository {name}: tool.repository_remove_failed: Tools still reference it"
                    ));
                } else {
                    tdb::delete_repository(repo.id).await.map_err(db_err)?;
                }
            }
            _ => {
                let code = outcome["error_code"]
                    .as_str()
                    .filter(|c| c.starts_with("tool."))
                    .unwrap_or("tool.repository_failed");
                let detail =
                    orbit_redact::redact_credentials(outcome["error"].as_str().unwrap_or("failed"));
                tdb::set_repository_status(repo.id, "failed", Some(code), now)
                    .await
                    .map_err(db_err)?;
                failures.push(format!("apt repository {name}: {code}: {detail}"));
            }
        }
    }
    Ok(())
}

/// What a converge of `tool` counts as when it fails: its first install, or an update.
fn verb_of(tool: &Tool) -> &'static str {
    if tool.status == "installing" || tool.failed_operation.as_deref() == Some("install") {
        "install"
    } else {
        "update"
    }
}

/// tool.converge (`tool:converge`): every chosen Tool, whatever the node reports.
/// The calling Operation holds the node ([`crate::operations::run_held`]).
pub async fn converge(state: AppState, node: String, ids: Vec<i64>) -> JobResult {
    let order = step_order_id(action::TOOL_CONVERGE, "tools");
    let tools = tools_by_id(&node, &ids).await?;
    require_online(&state, &node).await?;
    // A `tool.converge` Operation keeps its documented failure shape: code and text only.
    converge_tools(&state, &node, &tools, order)
        .await
        .map_err(|e| {
            JobError::from_parts(
                e.message().to_owned(),
                Some(e.code().to_owned()),
                e.phase().map(str::to_owned),
            )
        })
}

/// tool.apt_repository_add: publishes the repository with its owned packages' pins.
/// The calling Operation holds the node ([`crate::operations::run_held`]).
pub async fn apt_repository_add(state: AppState, id: i64) -> JobResult {
    let repo = tdb::get_repository(id)
        .await
        .map_err(db_err)?
        .ok_or("the apt repository was removed")?;
    let params = json!({
        "repository": repo.agent_input(),
        "packages": tdb::repository_packages(id, None).await.map_err(db_err)?,
    });
    let res = match require_online(&state, &repo.node).await {
        Ok(()) => send_action(&state, &repo.node, action::TOOL_APT_REPOSITORY_ADD, params).await,
        Err(e) => Err(e),
    };
    let (status, code) = match &res {
        Ok(_) => ("ready", None),
        Err(e) => ("failed", Some(error_code(e))),
    };
    tdb::set_repository_status(id, status, code, Utc::now())
        .await
        .map_err(db_err)?;
    res
}

/// tool.apt_repository_remove: removes the repository's files; then the record goes.
/// The calling Operation holds the node ([`crate::operations::run_held`]).
pub async fn apt_repository_remove(state: AppState, id: i64) -> JobResult {
    let repo = tdb::get_repository(id)
        .await
        .map_err(db_err)?
        .ok_or("the apt repository was removed")?;
    let res = match require_online(&state, &repo.node).await {
        Ok(()) => {
            send_action(
                &state,
                &repo.node,
                action::TOOL_APT_REPOSITORY_REMOVE,
                json!({"name": repo.name}),
            )
            .await
        }
        Err(e) => Err(e),
    };
    match &res {
        Ok(_) => tdb::delete_repository(id).await,
        Err(e) => tdb::set_repository_status(id, "failed", Some(error_code(e)), Utc::now()).await,
    }
    .map_err(db_err)?;
    res
}

/// Loads the selected Tools in scope order and drops any that are no longer desired.
pub async fn tools_by_id(node: &str, ids: &[i64]) -> Result<Vec<Tool>, String> {
    let mut desired: std::collections::HashMap<i64, Tool> = tdb::list(node)
        .await
        .map_err(db_err)?
        .into_iter()
        .filter(|t| crate::converge::desired_tool(t).is_some())
        .map(|t| (t.id, t))
        .collect();
    Ok(ids.iter().filter_map(|id| desired.remove(id)).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use orbit_proto::InstallRecord;

    const DIGEST: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn heartbeat(install: Option<InstallRecord>, runtime: Option<&str>) -> AgentState {
        AgentState {
            version: "0.1.0".into(),
            started_at: Utc::now(),
            runtime_version: runtime.map(Into::into),
            sha256: Some(DIGEST.into()),
            install,
            seal_key: String::new(),
            ai_router_direct_ready: false,
            hub_public_key: None,
            hub_url: None,
        }
    }

    fn swap(id: Uuid, outcome: InstallOutcome, error: Option<&str>) -> InstallRecord {
        InstallRecord {
            id,
            version: "v2".into(),
            previous: "v1".into(),
            outcome,
            error: error.map(Into::into),
            error_code: None,
            busy_reason: None,
            at: Utc::now(),
        }
    }

    #[test]
    fn a_swap_ends_only_with_the_heartbeat_that_reports_it() {
        let id = Uuid::new_v4();
        // No record, another swap, or this swap still running: keep waiting.
        assert!(swap_outcome(&heartbeat(None, Some("v1")), id, "v2").is_none());
        let other = swap(Uuid::new_v4(), InstallOutcome::Installed, None);
        assert!(swap_outcome(&heartbeat(Some(other), Some("v2")), id, "v2").is_none());
        let running = swap(id, InstallOutcome::Swapping, None);
        assert!(swap_outcome(&heartbeat(Some(running), Some("v1")), id, "v2").is_none());

        let done = swap(id, InstallOutcome::Installed, None);
        assert_eq!(
            swap_outcome(&heartbeat(Some(done.clone()), Some("v2")), id, "v2")
                .map(|outcome| outcome.map_err(|failed| failed.error)),
            Some(Ok(DIGEST))
        );
        let hb = heartbeat(Some(done), Some("v1"));
        let drift = swap_outcome(&hb, id, "v2").unwrap();
        assert!(
            drift
                .unwrap_err()
                .error
                .message()
                .starts_with("tool.agent_runtime_drift")
        );

        let back = swap(
            id,
            InstallOutcome::RolledBack,
            Some("tool.agent_health_check_failed: no heartbeat"),
        );
        let hb = heartbeat(Some(back), Some("v1"));
        let err = swap_outcome(&hb, id, "v2").unwrap();
        assert_eq!(
            error_code(&err.unwrap_err().error),
            "tool.agent_health_check_failed"
        );
        let lost = swap(id, InstallOutcome::RollbackFailed, Some("x"));
        let hb = heartbeat(Some(lost), None);
        let err = swap_outcome(&hb, id, "v2").unwrap();
        assert_eq!(
            error_code(&err.unwrap_err().error),
            "tool.agent_rollback_failed"
        );
    }

    /// Only the swap record's structured field names a busy cause, and only with the busy code.
    #[test]
    fn a_busy_swap_keeps_the_structured_reason_from_its_record() {
        let id = Uuid::new_v4();
        let refused = |code: &str, reason: Option<BusyReason>, error: &str| {
            let mut record = swap(id, InstallOutcome::RolledBack, Some(error));
            record.error_code = Some(code.into());
            record.busy_reason = reason;
            let wire = serde_json::to_value(record).unwrap();
            if reason.is_none() {
                assert!(wire.get("busy_reason").is_none());
            }
            let record = serde_json::from_value(wire).unwrap();
            let failed = swap_outcome(&heartbeat(Some(record), Some("v1")), id, "v2")
                .unwrap()
                .unwrap_err();
            (failed.error.code().to_owned(), failed.busy_reason)
        };
        assert_eq!(
            refused(
                AGENT_UPDATE_BUSY,
                Some(BusyReason::ReplicaTransfer),
                "tool.agent_update_busy: a development replica transfer still streams"
            ),
            (
                AGENT_UPDATE_BUSY.to_owned(),
                Some(BusyReason::ReplicaTransfer)
            )
        );
        assert_eq!(
            refused(AGENT_UPDATE_BUSY, Some(BusyReason::SwapPending), "pending").1,
            Some(BusyReason::SwapPending)
        );
        assert_eq!(
            refused(
                AGENT_UPDATE_BUSY,
                Some(BusyReason::ActiveOrders),
                "orders still ran: op.instance.check.0 after 30s"
            ),
            (AGENT_UPDATE_BUSY.to_owned(), Some(BusyReason::ActiveOrders))
        );
        // The same words in the text, but no structured reason: no busy cause is inferred.
        assert_eq!(
            refused(
                AGENT_UPDATE_BUSY,
                None,
                "tool.agent_update_busy: a development replica transfer still streams"
            ),
            (AGENT_UPDATE_BUSY.to_owned(), None)
        );
        // A reason next to another code is never read.
        assert_eq!(
            refused(
                "tool.agent_health_check_failed",
                Some(BusyReason::ReplicaTransfer),
                "x"
            )
            .1,
            None
        );
    }

    #[test]
    fn error_codes_come_from_the_agent_answer() {
        assert_eq!(
            error_code(&JobError::coded("tool.package_held", "jq is held at 1.7")),
            "tool.package_held"
        );
        assert_eq!(
            error_code(&JobError::from("node n1 is offline")),
            "tool.manager_failed"
        );
        assert_eq!(
            error_code(&JobError::from("timeout: no receipt")),
            "tool.manager_failed"
        );
    }

    #[laravel::test(app = crate::app::testing)]
    async fn input_sends_stored_tool_manager_directly_on_wire() {
        let now = Utc::now();
        let make_tool = |id: i64, manager: &str, package: &str| Tool {
            id,
            pinned: false,
            node: "n1".into(),
            manager: manager.into(),
            package: package.into(),
            display_name: None,
            desired_version: Some("v2".into()),
            version_constraint: None,
            apt_repository_id: None,
            repository: None,
            release: None,
            status: "installed".into(),
            installed_version: Some("v1".into()),
            previous_version: None,
            managed: true,
            observation: None,
            installed_at: None,
            delivery_attempts: 0,
            available_version: None,
            needs_quit: false,
            updates_checked_at: None,
            failed_operation: None,
            error_code: None,
            owned: true,
            for_devices: false,
            resting: false,
            confirmed_intent: None,
            created_at: now,
            updated_at: now,
        };
        let core = make_tool(1, tdb::ORBIT_MANAGER, tdb::AGENT_PACKAGE);
        let non_core_orbit = make_tool(2, tdb::ORBIT_MANAGER, "example-app");
        let apt = make_tool(3, "apt", "jq");

        assert_eq!(
            input(&core, false).await.unwrap()["manager"],
            tdb::ORBIT_MANAGER
        );
        assert_eq!(
            input(&non_core_orbit, false).await.unwrap()["manager"],
            tdb::ORBIT_MANAGER
        );
        assert_eq!(input(&apt, false).await.unwrap()["manager"], "apt");

        let converged = converge_params(&[core, non_core_orbit, apt]).await.unwrap();
        let managers: Vec<&str> = converged["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["manager"].as_str().unwrap())
            .collect();
        assert_eq!(managers, [tdb::ORBIT_MANAGER, tdb::ORBIT_MANAGER, "apt"]);
    }
}
