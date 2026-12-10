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
    locks::{Key, ResourceKind},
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

pub(super) fn eligible(gateway: &AppState, node: &db::Node) -> bool {
    node.agent && node.platform == "linux" && gateway.presence.is_online(&node.name)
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
    nodes: Vec<String>,
    repin: Vec<Tool>,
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
            behind: false,
        };
        for node in nodes {
            if let Some(sha) = agent_sha
                && let Some(tool) =
                    tools::find(&node.name, tools::AGENT_MANAGER, tools::AGENT_PACKAGE).await?
            {
                if tool.desired_version.as_deref() != Some(sha) || tool.release.is_none() {
                    batch.repin.push(tool);
                } else {
                    let heartbeat = gateway.presence.online_heartbeat(&node.name);
                    let running = heartbeat
                        .as_ref()
                        .and_then(|hb| hb.runtime_version.as_deref())
                        .or(tool.installed_version.as_deref());
                    batch.behind |= running != Some(sha);
                }
            }
            batch.nodes.push(node.name);
        }
        Ok(batch)
    }

    fn needs_rollout(&self, full: bool, agent_changed: bool) -> bool {
        !self.nodes.is_empty() && (full || agent_changed || self.behind || !self.repin.is_empty())
    }
}

/// Resolve any asset before acquiring node locks. Recheck the batch under the admission transaction.
pub(super) async fn roll_out<P>(
    gateway: &AppState,
    fleet: &State,
    gateway_sha: &str,
    agent_sha: Option<&str>,
    gate: &Gate<'_>,
    resolve_pin: impl FnOnce(String) -> P + Send,
) -> Result<Work>
where
    P: Future<Output = ApiResult<Release>> + Send,
{
    let full = fleet.gateway_changed(gateway_sha);
    let agent_changed = fleet.last_rolled_out_agent_sha.as_deref() != agent_sha;
    let batch = Batch::select(gateway, agent_sha).await?;
    if !batch.needs_rollout(full, agent_changed) {
        return Ok(Work::Idle);
    }
    let mut rollout = Rollout::new(gateway_sha, agent_sha, batch.nodes);
    let pin = if let Some(sha) = agent_sha.filter(|_| !batch.repin.is_empty()) {
        Some(resolve_pin(sha.to_owned()).await)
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
