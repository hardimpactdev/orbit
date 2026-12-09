//! Production Instance Operations. A production Instance runs in release containers on an app-prod node (Orbit's
//! ADR 0263); the node carries out each whole action and the Gateway records what it reads back.
//!
//! - `instance.clone`: reads the candidate's branch, commit and workspace status. The node creates the shared volume
//!   and release folder, then the Gateway publishes the Route. Caddy answers 503 until the first deploy sets the
//!   upstream through its admin socket.
//! - `instance.deploy`: the capacity check (the node reads its free memory, pool space and what its release containers
//!   really hold; the Gateway works out and reserves what the release needs, so parallel deploys on one node cannot
//!   overcommit it), then the whole release (`instance.deploy`, `"flavor": "production"`), then the readback.
//! - `instance.rollback`: the retained `old` serves again (`instance.rollback`), then the readback.
//!
//! The readback (`instance.release_read`) runs after every deploy and rollback, also a failed one, so the Gateway
//! records what really serves.
//!
//! Each release carries the Instance's Processes, Schedules and the access its attachments need, so all of them follow
//! the live container (Orbit's handover).

use crate::operations::JobError;

use std::time::Instant;

use chrono::Utc;
use orbit_proto::action;
use orbit_proto::production::{Capacity, HEALTH_PATH, Memory};
use serde_json::{Value, json};

use super::instances::{
    self as ops, application, finish_failed_provision_rollback, load, publish_routes, render_env,
    secs, web_root,
};
use super::processes as jobs;
use super::schedules;
use super::{
    JobResult, current_operation, db_err, load_step, record_step, require_online, send_action,
};
use crate::locks::{Key, ResourceKind};
use crate::{
    AppState,
    api::routes::published,
    db::{
        capacity::{self as cdb, Held},
        instances::{self as idb, Instance, status},
        projects::Project,
        routes as rdb,
    },
};

pub const CLONE: &str = "instance.clone";
pub const ROLLBACK: &str = "instance.rollback";
/// `env:sync` of a production Instance.
pub const ENV_SYNC: &str = "env.sync";

/// The environment a Project process names to run in a production Instance.
pub const PRODUCTION: &str = "production";

const GIB: u64 = 1024 * 1024 * 1024;

const STEP_ROLLBACK_START: &str = "rollback.start";

/// `instance.clone`: checks the candidate, prepares the shared volume and release folder, and publishes the Route.
pub async fn clone(state: AppState, id: i64) -> JobResult {
    if let Some(rollback) = load_step(STEP_ROLLBACK_START).await? {
        return finish_failed_provision_rollback(&state, id, &rollback).await;
    }
    match clone_phases(&state, id).await {
        Ok(out) => {
            idb::set_status(id, status::ACTIVE, Utc::now())
                .await
                .map_err(db_err)?;
            Ok(out)
        }
        Err(e) => {
            let rollback = json!(e.map_message(|text| orbit_redact::redact_credentials(&text)));
            record_step(STEP_ROLLBACK_START, &rollback).await?;
            finish_failed_provision_rollback(&state, id, &rollback).await
        }
    }
}

async fn clone_phases(state: &AppState, id: i64) -> JobResult {
    let started = Instant::now();
    let (i, p) = load(id).await?;
    let candidate_id = i
        .candidate_instance_id
        .ok_or_else(|| JobError::coded("instance.clone", "the Instance has no candidate"))?;
    let candidate = idb::get(candidate_id)
        .await
        .map_err(db_err)?
        .ok_or_else(|| {
            JobError::coded(
                "instance.candidate_unavailable",
                "the candidate Instance was removed",
            )
        })?;
    require_online(state, &candidate.node).await?;
    require_online(state, &i.node).await?;
    super::power::ensure_awake(state, &candidate, Some("candidate-wake")).await?;
    let mut phases = serde_json::Map::new();
    // Orbit's "Check candidate source": the tree can change after admission, and the release builds from it.
    let t = Instant::now();
    let source = send_action(
        state,
        &candidate.node,
        action::INSTANCE_SOURCE_READ,
        json!({"instance_id": candidate.id}),
    )
    .await?;
    if source["dirty"] == true {
        return Err(JobError::coded(
            "instance.clone_source_dirty",
            "the candidate's workspace has uncommitted changes",
        ));
    }
    let branch = source["branch"].as_str().ok_or_else(|| {
        JobError::coded(
            "instance.clone_source_detached",
            "the candidate's workspace is on no branch",
        )
    })?;
    let commit = source["commit"].as_str().ok_or_else(|| {
        JobError::coded(
            "instance.clone_source_empty",
            "the candidate's workspace has no commit",
        )
    })?;
    idb::set_production(id, candidate.id, branch, commit, Utc::now())
        .await
        .map_err(db_err)?;
    phases.insert(
        "candidate".into(),
        json!({"state": "done", "seconds": secs(t)}),
    );
    let t = Instant::now();
    let made = send_action(
        state,
        &i.node,
        action::INSTANCE_CREATE,
        json!({"flavor": "production", "instance_id": i.id}),
    )
    .await?;
    phases.insert(
        "volume".into(),
        json!({"state": "done", "seconds": secs(t)}),
    );
    let t = Instant::now();
    let route = publish_routes(state, &i).await?;
    phases.insert("route".into(), json!({"state": "done", "seconds": secs(t)}));
    // The production Schedules wait for the first release, which installs them.
    let scheduled = schedules::record_for_production(&i, &p).await?;
    Ok(json!({
        "schedules": scheduled,
        "instance_id": i.id,
        "candidate_instance_id": candidate.id,
        "branch": branch,
        "commit": commit,
        "volume": made["volume"],
        "route": route,
        "phases": phases,
        "seconds": secs(started),
    }))
}

/// The Routes a release checks and switches: the Instance's active ones, as Caddy serves them. A Route that failed,
/// is pending, or is being removed serves nothing, so the node neither probes nor switches for it.
async fn release_routes(i: &Instance) -> Result<Vec<Value>, JobError> {
    let routes: Vec<Value> = published(rdb::for_instance(i.id).await.map_err(db_err)?, &[])
        .into_iter()
        .map(|r| json!({"domain": r.domain, "publication": r.publication}))
        .collect();
    if routes.is_empty() {
        return Err(JobError::coded(
            "deployment.route_unavailable",
            "the Instance needs an active Route for release readiness and traffic switching",
        ));
    }
    Ok(routes)
}

/// The release's plan, as the node's `instance.deploy` and `instance.rollback` take it. Its `environment` is a secret.
async fn plan(
    state: &AppState,
    i: &Instance,
    p: &Project,
    commit: &str,
    routes: Vec<Value>,
    prepared: &jobs::InstancePlan,
) -> Result<Value, JobError> {
    let operation = current_operation()
        .ok_or("a release runs inside an Operation")?
        .to_string();
    let root = web_root(i, p).ok_or_else(|| {
        JobError::coded(
            "deployment.not_ready",
            "a production Instance serves web pages",
        )
    })?;
    let app = application(i, p);
    let relative = app
        .strip_prefix(ops::WORKSPACE)
        .map(|r| r.trim_start_matches('/'))
        .unwrap_or_default();
    // The Instance's shared paths, relative to the repository root; by default Orbit's: the application's `storage`.
    let shared: Vec<String> = match &i.shared_paths {
        Some(paths) => paths.clone(),
        None => default_shared_paths(p, relative),
    };
    let steps = crate::db::steps::deploy_steps(i.id).await.map_err(db_err)?;
    let (before, after): (Vec<_>, Vec<_>) = steps
        .into_iter()
        .partition(|s| s.phase == crate::db::steps::phase::BEFORE);
    let step = |s: crate::db::steps::DeployStep| {
        json!({"name": s.name, "command": s.command, "timeout_seconds": s.timeout_seconds,
            "required": s.required})
    };
    Ok(json!({
        "flavor": "production",
        "instance_id": i.id,
        "instance_name": i.name,
        "operation": operation,
        "commit": commit,
        "expected_live": i.release_live,
        "repository_url": p.repository_url,
        "branch": i.deployment_branch(),
        "routes": routes,
        "health_path": HEALTH_PATH,
        "application": app,
        "web": {"root": root, "application": app},
        "shared_paths": shared,
        "environment": render_env(&i.environment),
        "steps": before.into_iter().map(step).collect::<Vec<_>>(),
        "after_steps": after.into_iter().map(step).collect::<Vec<_>>(),
        "processes": jobs::instance_params(&prepared.records),
        "schedules": schedules::release_definitions(i, p).await?,
        "access": super::attach::current_access(i, &state.domain_suffix).await.map_err(db_err)?,
    }))
}

/// Orbit's shared path default for a Project type: a Laravel app shares its application's `storage`; others share
/// nothing.
pub fn default_shared_paths(p: &Project, application_relative: &str) -> Vec<String> {
    if p.kind != "laravel-app" {
        return Vec::new();
    }
    vec![if application_relative.is_empty() {
        "storage".into()
    } else {
        format!("{application_relative}/storage")
    }]
}

fn target(i: &Instance, p: &Project) -> jobs::InstanceTarget {
    jobs::InstanceTarget {
        instance_id: i.id,
        node: i.node.clone(),
        project_id: p.id,
        role: jobs::InstanceRole::Production,
        application: application(i, p),
        clone_source: None,
        for_create: false,
    }
}

/// instance.deploy of a production Instance: capacity, the release, the readback.
pub async fn deploy(
    state: &AppState,
    i: &Instance,
    p: &Project,
    commit: Option<String>,
) -> JobResult {
    let started = Instant::now();
    require_online(state, &i.node).await?;
    // The first release builds the commit the clone took; later ones the named commit, else the commit already
    // recorded for this Operation (on resume after a restart), else the branch's head (Orbit's `RemoteBranchHeads`).
    let commit = match commit {
        Some(c) => Some(c),
        None => super::deployments::recorded_commit().await?,
    };
    let commit = match (commit, &i.release_live) {
        (Some(c), _) => c,
        (None, None) => i.starting_commit.clone().ok_or_else(|| {
            JobError::coded(
                "deployment.selection_invalid",
                "the Instance has no commit to deploy",
            )
        })?,
        (None, Some(_)) => {
            let branch = i.deployment_branch().ok_or_else(|| {
                JobError::coded(
                    "deployment_config.unavailable",
                    "the Instance has no deployment branch",
                )
            })?;
            crate::source::head(state, p, branch)
                .await
                .map_err(|e| JobError::from(format!("source: {e}")).with_code(e.code()))?
        }
    };
    super::deployments::resolved(&commit).await?;
    if [&i.release_live, &i.release_old].contains(&&Some(commit.clone())) {
        return Err(JobError::coded(
            "deployment.selection_invalid",
            format_args!(
                "{commit} is already retained as live or old; deploy another commit, or roll back to old"
            ),
        ));
    }
    let routes = release_routes(i).await?;
    let t = Instant::now();
    let operation = current_operation()
        .ok_or("a release runs inside an Operation")?
        .to_string();
    reserve(state, i, &operation).await?;
    let capacity_secs = secs(t);
    let released = release(state, i, p, &commit, routes).await;
    // The release ended: its preparation and candidate hold nothing the node's figures do not show.
    cdb::free(&operation).await.map_err(db_err)?;
    let (prepared, res) = released?;
    finish(
        state,
        ReleaseFinish {
            instance: i,
            commit: &commit,
            prepared: &prepared,
            started,
            capacity_secs: Some(capacity_secs),
        },
        res,
    )
    .await
}

/// The deploy's release on the node, once its capacity is reserved.
async fn release(
    state: &AppState,
    i: &Instance,
    p: &Project,
    commit: &str,
    routes: Vec<Value>,
) -> Result<(jobs::InstancePlan, JobResult), JobError> {
    // Only a deploy fetches, so only a deploy mints: a rollback never asks GitHub. Before the Processes are prepared, so
    // a failed mint leaves none behind.
    let source_token =
        crate::github::source_token(&state.github_api, p, crate::github::Access::Read)
            .await?
            .map(|t| t.token);
    let prepared = jobs::plan_instance_processes(&target(i, p)).await?;
    let mut params = match plan(state, i, p, commit, routes, &prepared).await {
        Ok(params) => params,
        Err(e) => {
            jobs::abandon_instance_plan(&prepared).await?;
            return Err(e);
        }
    };
    params["source_token"] = json!(source_token);
    let res = send_action(state, &i.node, action::INSTANCE_DEPLOY, params).await;
    Ok((prepared, res))
}

/// The reservation: the node's free memory and pool space less what the other running deploys on the node reserved must
/// cover this deploy's real need ([`need`]), which it then reserves (its RAM without the 1 GiB headroom, which the node
/// keeps once, and its pool space). A resumed Operation keeps the reservation it made; it still reads the figures, so its orders keep
/// their ids.
async fn reserve(state: &AppState, i: &Instance, operation: &str) -> Result<(), JobError> {
    // One capacity check and reservation at a time, so two deploys never both count the same free memory.
    let _one = state
        .locks
        .claim([Key::new(ResourceKind::Capacity, &i.node)], None)
        .await
        .map_err(|_| "the capacity lock was not taken")?;
    let figures = send_action(
        state,
        &i.node,
        action::INSTANCE_CAPACITY_READ,
        json!({"instance_id": i.id}),
    )
    .await?;
    if cdb::of(operation).await.map_err(db_err)?.is_some() {
        return Ok(());
    }
    let figures = serde_json::from_value(figures).map_err(|e| {
        JobError::coded(
            "deployment.node_capacity",
            format_args!("invalid node measurements: {e}"),
        )
    })?;
    let need = need(&figures)?;
    let others = cdb::others(&i.node, operation).await.map_err(db_err)?;
    admit(&need, others)?;
    let held = Held {
        ram: need.ram.saturating_sub(GIB),
        pool: need.disk,
    };
    cdb::reserve(operation, &i.node, i.id, held, Utc::now())
        .await
        .map_err(|error| db_err(error).into())
}

/// instance.rollback: the retained `old` serves again. Its history row pauses automatic deployment and blocks the
/// commit it moves away from.
pub async fn rollback(state: AppState, id: i64) -> JobResult {
    let (i, p) = load(id).await?;
    let run = super::deployments::Run {
        instance_id: i.id,
        node: &i.node,
        kind: crate::db::deployments::kind::ROLLBACK,
        origin: crate::db::deployments::origin::MANUAL,
        branch: i.deployment_branch(),
        commit: i.release_old.as_deref(),
        from_commit: i.release_live.as_deref(),
    };
    super::deployments::tracked(run, roll_back(&state, &i, &p)).await
}

async fn roll_back(state: &AppState, i: &Instance, p: &Project) -> JobResult {
    let started = Instant::now();
    let (i, p) = (i.clone(), p.clone());
    require_online(state, &i.node).await?;
    let old = i.release_old.clone().ok_or_else(|| {
        JobError::coded(
            "rollback.release_not_retained",
            "the Instance has no retained release",
        )
    })?;
    let routes = release_routes(&i).await?;
    let prepared = jobs::plan_instance_processes(&target(&i, &p)).await?;
    let mut params = match plan(state, &i, &p, &old, routes, &prepared).await {
        Ok(params) => params,
        Err(e) => {
            jobs::abandon_instance_plan(&prepared).await?;
            return Err(e);
        }
    };
    // A rollback runs no deploy steps.
    params["steps"] = json!([]);
    params["after_steps"] = json!([]);
    let res = send_action(state, &i.node, action::INSTANCE_ROLLBACK, params).await;
    finish(
        state,
        ReleaseFinish {
            instance: &i,
            commit: &old,
            prepared: &prepared,
            started,
            capacity_secs: None,
        },
        res,
    )
    .await
}

/// env.sync of a production Instance (Orbit's production `env:sync`): the live release gets the `.env` the Gateway
/// renders from the Instance's values, its configuration cache again when it has one and a web server reload; then the
/// Instance's running Processes that restart on deploy restart. The next deploy renders the same `.env`. Before the
/// first release it contacts no node and answers `release: pending`.
pub async fn sync_environment(state: AppState, id: i64) -> JobResult {
    let (i, p) = load(id).await?;
    sync_environment_with(&state, &i, &p, None).await
}

/// Renders a release's `.env` from the supplied Instance, including any candidate values, in a named step.
pub(crate) async fn sync_environment_step(state: &AppState, i: &Instance, step: &str) -> JobResult {
    let p = ops::project_by_id(i.project_id).await?;
    sync_environment_with(state, i, &p, Some(step)).await
}

async fn sync_environment_with(
    state: &AppState,
    i: &Instance,
    p: &Project,
    step: Option<&str>,
) -> JobResult {
    let started = Instant::now();
    if i.release_live.is_none() {
        // No release holds a `.env` yet: the first release renders the stored values.
        return Ok(json!({"instance_id": i.id, "release": "pending"}));
    }
    require_online(state, &i.node).await?;
    let restart: Vec<Value> = crate::db::processes::list_processes(
        &crate::db::processes::Owner::Instance(i.id),
        None,
        1000,
    )
    .await
    .map_err(db_err)?
    .into_iter()
    .filter(|p| {
        p.desired_state == "running" && p.spec.get("restart_on_deploy") != Some(&json!(false))
    })
    .map(|p| json!({"process_id": p.id, "name": p.name}))
    .collect();
    let params = json!({
        "flavor": "production",
        "instance_id": i.id,
        "application": application(i, p),
        "environment": render_env(&i.environment),
        "restart": restart,
    });
    let out = match step {
        Some(step) => {
            super::send_step(
                state,
                &i.node,
                action::INSTANCE_RELEASE_ENVIRONMENT,
                step,
                params,
            )
            .await?
        }
        None => send_action(state, &i.node, action::INSTANCE_RELEASE_ENVIRONMENT, params).await?,
    };
    Ok(json!({
        "instance_id": i.id,
        "live": out["live"],
        "runtime": out["runtime"],
        "restarted": out["restarted"],
        "seconds": secs(started),
    }))
}

struct ReleaseFinish<'a> {
    instance: &'a Instance,
    /// The commit the release action switches to.
    commit: &'a str,
    prepared: &'a jobs::InstancePlan,
    started: Instant,
    capacity_secs: Option<f64>,
}

async fn record_readback(
    instance_id: i64,
    r: &Value,
    now: chrono::DateTime<Utc>,
) -> crate::db::Result<()> {
    let container = r["live"]
        .as_str()
        .map(|sha| format!("instance-{instance_id}-{}", &sha[..sha.len().min(12)]));
    idb::set_release(
        instance_id,
        &idb::Release {
            container: container.as_deref(),
            address: r["address"].as_str(),
            live: r["live"].as_str(),
            old: r["old"].as_str(),
            artifact: r["artifact"].as_str(),
        },
        now,
    )
    .await
}

/// Records the readback (after success and failure alike) and the Processes in one transaction.
async fn finish(state: &AppState, ctx: ReleaseFinish<'_>, res: JobResult) -> JobResult {
    let read = super::cancel::settling(send_action(
        state,
        &ctx.instance.node,
        action::INSTANCE_RELEASE_READ,
        json!({"instance_id": ctx.instance.id}),
    ))
    .await;
    let outcome = match &res {
        Ok(out) => jobs::Outcome::Installed(&out["started"]),
        Err(_) => {
            // A failure before the switch leaves the previous release serving with its units; one after it (a
            // required after-activation step, or the cleanup) leaves the new release serving with the units it
            // checked.
            let switched = read
                .as_ref()
                .is_ok_and(|r| r["live"].as_str() == Some(ctx.commit));
            if switched {
                jobs::Outcome::Installed(&Value::Null)
            } else {
                jobs::Outcome::Unchanged
            }
        }
    };
    let instance_id = ctx.instance.id;
    let read_ok = read.as_ref().ok();
    let removed = crate::db::transaction(async |_| {
        if let Some(r) = read_ok {
            record_readback(instance_id, r, Utc::now()).await?;
        }
        jobs::record_result(ctx.prepared, outcome).await
    })
    .await
    .map_err(db_err)?;
    let out = match res {
        Ok(out) => out,
        Err(e) => {
            return Err(match read {
                Ok(_) => e,
                Err(r) => {
                    let code = if e.code() == orbit_proto::rpc::CANCELLED {
                        "deployment.selection_unconfirmed"
                    } else {
                        e.code()
                    }
                    .to_owned();
                    e.map_message(|text| {
                        format!(
                            "{text}; deployment.selection_unconfirmed: the readback failed too: {r}"
                        )
                    })
                    .with_code(code)
                }
            });
        }
    };
    let read =
        read.map_err(|e| JobError::coded("deployment.selection_unconfirmed", format_args!("{e}")))?;
    let mut phases = out["phases"].clone();
    if let Some(s) = ctx.capacity_secs {
        phases["capacity"] = json!({"state": "done", "seconds": s});
    }
    Ok(json!({
        "instance_id": ctx.instance.id,
        "action": out["action"],
        "commit": out["commit"],
        "live": read["live"],
        "old": read["old"],
        "address": read["address"],
        "artifact": read["artifact"],
        "best_effort_failed": out["best_effort_failed"],
        "processes_removed": removed,
        "phases": phases,
        "seconds": secs(ctx.started),
    }))
}

/// Counts a container's non-cache resident charge and its swap. MemAvailable already includes reclaimable file
/// cache. An active cgroup must have a positive resident measurement.
fn held(memory: Option<Memory>) -> Result<(u64, u64), JobError> {
    let Some(memory) = memory else {
        return Ok((0, 0));
    };
    let resident = memory
        .current
        .saturating_sub(memory.active_file.saturating_add(memory.inactive_file));
    if resident == 0 {
        return Err(JobError::coded(
            "deployment.node_capacity",
            "a running release's memory could not be measured",
        ));
    }
    Ok((resident, memory.swap))
}

/// What a deploy needs on its node and what the node has free, in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Need {
    ram: u64,
    disk: u64,
    available_ram: u64,
    available_pool: u64,
}

/// What a release needs before a deploy, from what the node measured: live keeps serving while preparation and a
/// candidate run beside it, each holding what the release really holds (the larger of live's and preparation's resident
/// memory and swap), plus the live release's swapped-out memory and 1 GiB of headroom. Preparation's resident
/// charge is already out of the node's free memory. The pool takes the release plus a tenth of the pool
/// (at least 1 GiB).
fn need(f: &Capacity) -> Result<Need, JobError> {
    let (prep_resident, prep_swap) = held(f.preparation)?;
    let (live_resident, live_swap) = held(f.live)?;
    let working = prep_resident
        .saturating_add(prep_swap)
        .max(live_resident.saturating_add(live_swap));
    let ram = working
        .saturating_mul(2)
        .saturating_sub(prep_resident)
        .saturating_add(live_swap)
        .saturating_add(GIB);
    let total = f.pool.total;
    let release = f.live_build_bytes.unwrap_or(0);
    Ok(Need {
        ram,
        disk: release.saturating_add(GIB.max(total / 10)),
        available_ram: f.mem_available,
        available_pool: total.saturating_sub(f.pool.used),
    })
}

/// The check: what the node has free, less what other running deploys reserved, covers the need.
fn admit(n: &Need, reserved: Held) -> Result<(), JobError> {
    let ram = n.available_ram.saturating_sub(reserved.ram);
    if ram < n.ram {
        return Err(JobError::coded(
            "deployment.node_capacity",
            format_args!("ram needs {} bytes, {ram} unreserved", n.ram),
        ));
    }
    let pool = n.available_pool.saturating_sub(reserved.pool);
    if pool < n.disk {
        return Err(JobError::coded(
            "deployment.node_capacity",
            format_args!("pool needs {} bytes, {pool} unreserved", n.disk),
        ));
    }
    Ok(())
}

#[cfg(test)]
fn capacity(f: &Capacity) -> Result<(), JobError> {
    admit(&need(f)?, Held::default())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn memory(current: u64, active_file: u64, inactive_file: u64, swap: u64) -> Memory {
        Memory {
            current,
            active_file,
            inactive_file,
            swap,
        }
    }

    fn figures(live: Option<Memory>, ram_gib: u64) -> Capacity {
        Capacity {
            mem_available: ram_gib * GIB,
            pool: orbit_proto::production::Pool {
                total: 100 * GIB,
                used: 50 * GIB,
            },
            preparation: None,
            live,
            live_build_bytes: Some(2 * GIB),
        }
    }

    #[test]
    fn the_first_release_needs_only_the_headroom() {
        capacity(&figures(None, 2)).unwrap();
        let err = capacity(&figures(None, 0)).unwrap_err();
        assert!(
            err.message()
                .starts_with("deployment.node_capacity: ram needs"),
            "{err}"
        );
    }

    /// A live release that holds 5 GiB including 3 GiB of file cache leaves a 2 GiB working set. Its preparation
    /// and candidate need 2 GiB each, with 1 GiB of headroom.
    #[test]
    fn a_running_live_counts_its_resident_memory_without_file_cache() {
        let live = Some(memory(5 * GIB, GIB, 2 * GIB, 0));
        let n = need(&figures(live, 10)).unwrap();
        assert_eq!(n.ram, 5 * GIB);
        capacity(&figures(live, 10)).unwrap();
        capacity(&figures(live, 5)).unwrap();
        let err = capacity(&figures(live, 4)).unwrap_err();
        assert_eq!(
            err.message(),
            format!(
                "deployment.node_capacity: ram needs {} bytes, {} unreserved",
                5 * GIB,
                4 * GIB
            )
        );
        let unmeasured = Some(memory(GIB, GIB, 0, 0));
        assert!(
            capacity(&figures(unmeasured, 64))
                .unwrap_err()
                .message()
                .contains("could not be measured")
        );
    }

    /// Swap counts as held, and a running preparation's resident memory is already out of the node's free memory.
    #[test]
    fn swap_counts_and_a_running_preparation_is_not_counted_twice() {
        let mut f = figures(Some(memory(GIB, 0, 0, GIB)), 0);
        assert_eq!(need(&f).unwrap().ram, 6 * GIB);
        f.live = Some(memory(GIB, 0, 0, 0));
        f.preparation = Some(memory(3 * GIB, 0, 0, 0));
        // 2 × 3 GiB + 1 GiB − 3 GiB already resident.
        assert_eq!(need(&f).unwrap().ram, 4 * GIB);
    }

    #[test]
    fn the_pool_keeps_a_tenth_free_beside_the_release() {
        let mut f = figures(None, 8);
        f.pool.used = 89 * GIB;
        // 11 GiB free; the release takes 2 GiB and 10 GiB stays free.
        let err = capacity(&f).unwrap_err();
        assert!(
            err.message()
                .starts_with("deployment.node_capacity: pool needs"),
            "{err}"
        );
        f.pool.used = 88 * GIB;
        capacity(&f).unwrap();
    }

    /// Two deploys on one node: the second counts what the first reserved, so together they never overcommit it.
    #[test]
    fn a_second_deploy_counts_the_firsts_reservation() {
        // 4 GiB free; a first release needs 1 GiB of headroom.
        let n = need(&figures(None, 4)).unwrap();
        assert_eq!(n.ram, GIB);
        admit(&n, Held::default()).unwrap();
        admit(
            &n,
            Held {
                ram: 3 * GIB,
                pool: 0,
            },
        )
        .unwrap();
        let err = admit(
            &n,
            Held {
                ram: 3 * GIB + 1,
                pool: 0,
            },
        )
        .unwrap_err();
        assert_eq!(
            err.message(),
            format!(
                "deployment.node_capacity: ram needs {GIB} bytes, {} unreserved",
                GIB - 1
            )
        );
        let mut full = figures(None, 64);
        full.pool.used = 80 * GIB;
        let n = need(&full).unwrap();
        admit(
            &n,
            Held {
                ram: 0,
                pool: 8 * GIB,
            },
        )
        .unwrap();
        let err = admit(
            &n,
            Held {
                ram: 0,
                pool: 9 * GIB,
            },
        )
        .unwrap_err();
        assert!(
            err.message()
                .starts_with("deployment.node_capacity: pool needs"),
            "{err}"
        );
    }
}
