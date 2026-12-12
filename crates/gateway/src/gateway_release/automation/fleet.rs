//! Fleet rollout planning and its durable converge outcome.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    AppState,
    api::{self, ApiResult, converge},
    db::{
        self, Result,
        tools::{self, Release, Tool},
    },
    github::release::Platform,
    locks::{Key, ResourceKind},
    operations,
};

use super::{Gate, Work, decode, json_error};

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
                if !outdated(&tool, sha) {
                    // A macOS update reports its own outcome on the Tool and never retriggers the fleet.
                    if !linux {
                        continue;
                    }
                    let heartbeat = gateway.presence.online_heartbeat(&node.name);
                    let running = heartbeat
                        .as_ref()
                        .and_then(|hb| hb.runtime_version.as_deref())
                        .or(tool.installed_version.as_deref());
                    batch.behind |= running != Some(sha);
                } else if linux {
                    batch.repin.push(tool);
                } else {
                    batch.macos.push(tool);
                    continue;
                }
            }
            if linux {
                batch.nodes.push(node.name);
            }
        }
        Ok(batch)
    }

    fn needs_rollout(&self, full: bool, agent_changed: bool) -> bool {
        !self.nodes.is_empty() && (full || agent_changed || self.behind || !self.repin.is_empty())
    }
}

fn outdated(tool: &Tool, sha: &str) -> bool {
    tool.desired_version.as_deref() != Some(sha) || tool.release.is_none()
}

/// Starts a `tool.update` for each outdated macOS agent. A busy node waits for the next pass.
/// Without a macOS build for the commit, or with any other pin failure, macOS agents keep their pin
/// and the Linux rollout goes on.
async fn update_macos(
    gateway: &AppState,
    gate: &Gate<'_>,
    sha: &str,
    agents: &[Tool],
    pin: ApiResult<Release>,
) -> Result<()> {
    let pin = match pin {
        Ok(pin) => pin,
        Err(error) if error.code == "gateway.agent_asset_missing" => {
            tracing::info!(%sha, "no macOS agent build for this commit; macOS agents keep their pin");
            return Ok(());
        }
        Err(error) => {
            tracing::warn!(%sha, code = error.code, "macOS agent pin unavailable");
            return Ok(());
        }
    };
    for agent in agents {
        let Ok(claim) = gateway
            .locks
            .try_claim_all(ResourceKind::Node, std::slice::from_ref(&agent.node))
        else {
            continue;
        };
        let admitted = api::transaction(async || {
            if !gate.open().await? || db::has_running_node_operation(&agent.node).await? {
                return Ok(None);
            }
            let Some(tool) = tools::get(agent.id)
                .await?
                .filter(|tool| outdated(tool, sha))
            else {
                return Ok(None);
            };
            let repository = tool.apt_repository_id.zip(tool.repository.as_deref());
            let op =
                operations::tools::record_update(&tool, Some(sha), repository, Some(&pin)).await?;
            Ok(Some((tool.id, op)))
        })
        .await;
        match admitted {
            Ok(Some((id, op))) => {
                let held = claim.keys().to_vec();
                operations::run_held(gateway, op, claim, move |s| {
                    operations::tools::write(s, id, "update", held)
                });
            }
            Ok(None) => {}
            Err(error) => {
                tracing::warn!(node = %agent.node, code = error.code, "macOS agent update not admitted");
            }
        }
    }
    Ok(())
}

/// Resolve any asset before acquiring node locks. Recheck the batch under the admission transaction.
pub(super) async fn roll_out<P>(
    gateway: &AppState,
    fleet: &State,
    gateway_sha: &str,
    agent_sha: Option<&str>,
    gate: &Gate<'_>,
    mut resolve_pin: impl FnMut(String, Platform) -> P + Send,
) -> Result<Work>
where
    P: Future<Output = ApiResult<Release>> + Send,
{
    let full = fleet.gateway_changed(gateway_sha);
    let agent_changed = fleet.last_rolled_out_agent_sha.as_deref() != agent_sha;
    let batch = Batch::select(gateway, agent_sha).await?;
    if let Some(sha) = agent_sha
        && !batch.macos.is_empty()
    {
        let pin = resolve_pin(sha.to_owned(), Platform::DarwinArm64).await;
        update_macos(gateway, gate, sha, &batch.macos, pin).await?;
    }
    if !batch.needs_rollout(full, agent_changed) {
        return Ok(Work::Idle);
    }
    let mut rollout = Rollout::new(gateway_sha, agent_sha, batch.nodes);
    let pin = if let Some(sha) = agent_sha.filter(|_| !batch.repin.is_empty()) {
        Some(resolve_pin(sha.to_owned(), Platform::LinuxX86_64).await)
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
        Ok(work) => return Ok(work),
        Err(error) => error,
    };
    let busy = error.code == "operation.target_busy";
    rollout.operation_id = None;
    rollout.fail(
        if busy { Status::Busy } else { Status::Failed },
        error.code,
        &error.message,
    );
    db::transaction(async |_| {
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
    .await
}

#[cfg(test)]
mod tests;
