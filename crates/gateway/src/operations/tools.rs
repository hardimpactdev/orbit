//! Tool jobs: install, update, remove and converge a node's Tools, and add or remove its apt
//! repositories. Each sends one agent action (`docs/concepts/tools.mdx`) and records what the agent
//! answers on the Tool or repository record.
//!
//! The agent Tool answers an install or update that changes its version with `status: swapping`
//! and an `install_id`; the swap runs after the answer. The job then waits for the heartbeat that
//! reports that swap's outcome ([`wait_for_swap`], `dev/agent-tool-contract.md`).
//!
//! Every job reads its Tool or repository record when it starts, on its first run and after a Gateway restart alike
//! ([`resume`]): the agent input comes from the records (a repository login from its encrypted column), the Gateway
//! seals it for the node again, and the job sends the same order id, so the agent answers an order it already ran from
//! its journal. A resumed agent swap waits for its heartbeat again.

use crate::operations::JobError;

use std::time::Duration;

use chrono::Utc;
use orbit_proto::{Heartbeat, InstallOutcome, action};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{JobResult, db_err, send_action, send_order, step_order_id};
use crate::{
    AppState,
    db::{
        self,
        tools::{self as tdb, Intent, Tool},
    },
    locks::Claim,
};

/// Operation kinds.
pub const INSTALL: &str = "tool.install";
pub const UPDATE: &str = "tool.update";
pub const REMOVE: &str = "tool.remove";
pub const CONVERGE: &str = "tool.converge";
pub const APT_REPOSITORY_ADD: &str = "tool.apt_repository_add";
pub const APT_REPOSITORY_REMOVE: &str = "tool.apt_repository_remove";

/// How long a job waits for the heartbeat that reports an agent swap: up to 35 s of checks, a
/// rollback's 35 s more, and a heartbeat interval.
pub const SWAP_WAIT: Duration = Duration::from_secs(80);

/// Fails with `tool.node_offline` unless the node is known and online.
async fn require_online(state: &AppState, node: &str) -> Result<(), JobError> {
    super::require_online(state, node)
        .await
        .map_err(|e| JobError::coded("tool.node_offline", format_args!("{e}")))
}

/// The Tool record uses its manager failure code for errors outside the Tool domain.
fn error_code(error: &JobError) -> &str {
    let code = error.code();
    if code.starts_with("tool.") {
        code
    } else {
        "tool.manager_failed"
    }
}

/// The input an agent action takes for `tool`: the Tool, its repository with the login, the
/// repository's owned packages, and a release pin. `removing` leaves the Tool out of its
/// repository's packages; a write keeps it in.
pub async fn input(tool: &Tool, removing: bool) -> Result<Value, String> {
    let (repository, mut packages) = match tool.apt_repository_id {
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
        out["release"] = json!(release);
    }
    Ok(out)
}

async fn load(id: i64) -> Result<Tool, String> {
    tdb::get(id)
        .await
        .map_err(db_err)?
        .ok_or_else(|| format!("tool {id} was removed"))
}

/// tool.install and tool.update: sends the Tool and records the answer. `claim` holds the node.
/// `previous` is the installed Tool's intent before this write changed it (the Operation's input keeps it): when a
/// Process that runs the Tool fails its check and the agent rolls the Tool back (`tool.upgrade_rolled_back`), the
/// previous version runs again, so its intent comes back too (`dev/upgrade-contract.md`).
pub async fn write(
    state: AppState,
    id: i64,
    verb: &'static str,
    previous: Option<Intent>,
    claim: Claim,
) -> JobResult {
    let tool = load(id).await?;
    let kind = if verb == "install" {
        action::TOOL_INSTALL
    } else {
        action::TOOL_UPDATE
    };
    let res = match require_online(&state, &tool.node).await {
        Ok(()) => send_action(&state, &tool.node, kind, input(&tool, false).await?).await,
        Err(e) => Err(e),
    };
    let res = match res {
        Ok(out) => settle_swap(&state, &tool, out).await,
        Err(e) => Err(e),
    };
    drop(claim);
    match (&res, previous) {
        (Err(e), Some(before)) if error_code(e) == ROLLED_BACK => {
            tdb::restore(tool.id, &before, ROLLED_BACK, Utc::now())
                .await
                .map_err(db_err)?;
        }
        _ => record(&tool, verb, &res).await?,
    }
    res
}

/// The agent's answer when a Process failed its check on the new version and the previous one runs
/// again.
pub const ROLLED_BACK: &str = "tool.upgrade_rolled_back";

/// When `out` is an agent swap, waits for its outcome; the answer then reports the version that
/// runs.
async fn settle_swap(state: &AppState, tool: &Tool, mut out: Value) -> JobResult {
    if out["status"] != "swapping" {
        return Ok(out);
    }
    let id = out["install_id"]
        .as_str()
        .and_then(|s| Uuid::parse_str(s).ok())
        .ok_or_else(|| {
            JobError::coded(
                "tool.agent_swap_unconfirmed",
                "the swap answer has no install_id",
            )
        })?;
    let version = tool.desired_version.as_deref().unwrap_or_default();
    wait_for_swap(state, &tool.node, id, version).await?;
    out["status"] = json!("installed");
    out["installed_version"] = json!(version);
    Ok(out)
}

/// Waits for the heartbeat that reports swap `id` on `node`, then judges it ([`swap_outcome`]). It wakes on each change
/// of the presence view.
pub async fn wait_for_swap(
    state: &AppState,
    node: &str,
    id: Uuid,
    version: &str,
) -> Result<(), JobError> {
    let deadline = tokio::time::Instant::now() + SWAP_WAIT;
    let mut changes = state.presence.changes();
    loop {
        changes.mark_unchanged();
        if let Some(outcome) = state
            .presence
            .newest(node)
            .and_then(|hb| swap_outcome(&hb, id, version))
        {
            return outcome;
        }
        if tokio::time::timeout_at(deadline, changes.changed())
            .await
            .is_err()
        {
            return Err(JobError::coded(
                "tool.agent_swap_unconfirmed",
                format_args!(
                    "no heartbeat reported swap {id} within {}s; check the node",
                    SWAP_WAIT.as_secs()
                ),
            ));
        }
    }
}

/// What a heartbeat says about swap `id`: `None` while it does not report the swap's end.
pub fn swap_outcome(hb: &Heartbeat, id: Uuid, version: &str) -> Option<Result<(), JobError>> {
    let install = hb.install.as_ref().filter(|i| i.id == id)?;
    let error = || install.error.clone().unwrap_or_default();
    match install.outcome {
        InstallOutcome::Swapping => None,
        InstallOutcome::Installed if hb.runtime_version.as_deref() == Some(version) => Some(Ok(())),
        InstallOutcome::Installed => Some(Err(JobError::coded(
            "tool.agent_runtime_drift",
            format_args!(
                "the swap reported installed, but the agent runs {}",
                hb.runtime_version
                    .as_deref()
                    .unwrap_or("outside the agent folder")
            ),
        ))),
        InstallOutcome::RolledBack | InstallOutcome::RollbackFailed => {
            let code = install.error_code.clone().unwrap_or_else(|| {
                match install.outcome {
                    InstallOutcome::RolledBack => "tool.agent_health_check_failed",
                    _ => "tool.agent_rollback_failed",
                }
                .into()
            });
            Some(Err(JobError::from_parts(error(), Some(code), None)))
        }
    }
}

/// Records a write's outcome on the Tool.
async fn record(tool: &Tool, verb: &str, res: &JobResult) -> Result<(), String> {
    let now = Utc::now();
    match res {
        Ok(out) => tdb::set_installed(tool.id, out["installed_version"].as_str(), now).await,
        Err(e) => tdb::set_failed(tool.id, verb, error_code(e), now).await,
    }
    .map_err(db_err)
}

/// tool.remove: the agent removes an owned package (an unowned one only changes its repository's
/// preference); then the record goes. On failure the Tool stays, `failed` with `remove`.
pub async fn remove(state: AppState, id: i64, claim: Claim) -> JobResult {
    let tool = load(id).await?;
    let res = match require_online(&state, &tool.node).await {
        Ok(()) => {
            send_action(
                &state,
                &tool.node,
                action::TOOL_REMOVE,
                input(&tool, true).await?,
            )
            .await
        }
        Err(e) => Err(e),
    };
    drop(claim);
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
        let input = input(tool, false).await?;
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

/// Sends `tool.converge` for `tools` on `node` as order `order`, records each Tool's result and waits for an agent
/// swap. Fails when any Tool failed.
pub async fn converge_tools(
    state: &AppState,
    node: &str,
    tools: &[Tool],
    order: String,
) -> JobResult {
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
    let sent = send_order(
        state,
        node,
        action::TOOL_CONVERGE,
        converge_params(tools).await?,
        order,
    )
    .await;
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
    if let Some(results) = out["tools"].as_array_mut() {
        for result in results.iter_mut() {
            let Some(tool) = tools.iter().find(|t| result["id"] == json!(t.id)) else {
                continue;
            };
            let settled = if result["status"] == "failed" {
                Err(JobError::coded(
                    result["error_code"]
                        .as_str()
                        .unwrap_or("tool.manager_failed"),
                    result["error"].as_str().unwrap_or("failed"),
                ))
            } else {
                settle_swap(state, tool, result.clone()).await
            };
            match &settled {
                Ok(v) => *result = v.clone(),
                Err(e) => {
                    result["status"] = json!("failed");
                    result["error_code"] = json!(error_code(e));
                    failures.push(format!("tool {}/{}: {e}", tool.manager, tool.package));
                }
            }
            record(tool, verb_of(tool), &settled).await?;
        }
    }
    if failures.is_empty() {
        Ok(out)
    } else {
        Err(JobError::coded("tool.converge_failed", failures.join("; ")))
    }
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
pub async fn converge(state: AppState, node: String, ids: Vec<i64>, claim: Claim) -> JobResult {
    let order = step_order_id(action::TOOL_CONVERGE, "tools");
    let mut tools = Vec::new();
    for id in ids {
        tools.push(load(id).await?);
    }
    let res = match require_online(&state, &node).await {
        Ok(()) if tools.is_empty() => Ok(json!({"repositories": [], "tools": [], "changed": 0})),
        Ok(()) => converge_tools(&state, &node, &tools, order).await,
        Err(e) => Err(e),
    };
    drop(claim);
    res
}

/// tool.apt_repository_add: publishes the repository with its owned packages' pins.
pub async fn apt_repository_add(state: AppState, id: i64, claim: Claim) -> JobResult {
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
    drop(claim);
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
pub async fn apt_repository_remove(state: AppState, id: i64, claim: Claim) -> JobResult {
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
    drop(claim);
    match &res {
        Ok(_) => tdb::delete_repository(id).await,
        Err(e) => tdb::set_repository_status(id, "failed", Some(error_code(e)), Utc::now()).await,
    }
    .map_err(db_err)?;
    res
}

/// A node's Tools that converge sends, by id.
pub async fn tools_by_id(node: &str, ids: &[i64]) -> Result<Vec<Tool>, String> {
    let all = db::tools::list(node).await.map_err(db_err)?;
    Ok(all.into_iter().filter(|t| ids.contains(&t.id)).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use orbit_proto::InstallRecord;

    fn heartbeat(install: Option<InstallRecord>, runtime: Option<&str>) -> Heartbeat {
        Heartbeat {
            node: "n1".into(),
            version: "0.1.0".into(),
            started_at: Utc::now(),
            sent_at: Utc::now(),
            runtime_version: runtime.map(Into::into),
            sha256: None,
            install,
            seal_key: String::new(),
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
            swap_outcome(&heartbeat(Some(done.clone()), Some("v2")), id, "v2"),
            Some(Ok(()))
        );
        let drift = swap_outcome(&heartbeat(Some(done), Some("v1")), id, "v2").unwrap();
        assert!(
            drift
                .unwrap_err()
                .message()
                .starts_with("tool.agent_runtime_drift")
        );

        let back = swap(
            id,
            InstallOutcome::RolledBack,
            Some("tool.agent_health_check_failed: no heartbeat"),
        );
        let err = swap_outcome(&heartbeat(Some(back), Some("v1")), id, "v2").unwrap();
        assert_eq!(
            error_code(&err.unwrap_err()),
            "tool.agent_health_check_failed"
        );
        let lost = swap(id, InstallOutcome::RollbackFailed, Some("x"));
        let err = swap_outcome(&heartbeat(Some(lost), None), id, "v2").unwrap();
        assert_eq!(error_code(&err.unwrap_err()), "tool.agent_rollback_failed");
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
}
