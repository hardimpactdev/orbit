//! Production Instance Operations. A production Instance runs in release containers on an app-prod node (Orbit's
//! ADR 0263); the node carries out each whole action and the Gateway records what it reads back.
//!
//! - `instance.clone`: Orbit's `instance:clone CANDIDATE NODE NAME`. The candidate's workspace is read (branch, commit,
//!   clean tree); the node makes the Instance's shared volume and its upstream file with a 503 answer
//!   (`instance.create`, `"flavor": "production"`); then its Route goes live and imports that file. No container yet:
//!   the first deploy's candidate is the first release.
//! - `instance.deploy`: the capacity check (the node reads its figures, the Gateway does Orbit's arithmetic), then the
//!   whole release (`instance.deploy`, `"flavor": "production"`), then the readback.
//! - `instance.rollback`: the retained `old` serves again (`instance.rollback`), then the readback.
//!
//! The readback (`instance.release_read`) runs after every deploy and rollback, also a failed one, so the Gateway
//! records what really serves.

use std::time::Instant;

use chrono::Utc;
use orbit_proto::action;
use serde_json::{Value, json};

use super::instances::{
    self as ops, application, load, publish_routes, render_env, secs, web_root, withdraw_routes,
};
use super::processes as jobs;
use super::schedules as sched;
use super::{JobResult, current_operation, db_err, require_online, send_action};
use crate::{
    AppState,
    db::{
        instances::{self as idb, Instance, WakeActivity, status},
        projects::Project,
        routes as rdb,
        schedules::Schedule,
    },
};

pub const CLONE: &str = "instance.clone";
pub const ROLLBACK: &str = "instance.rollback";
/// `env:sync` of a production Instance.
pub const ENV_SYNC: &str = "env.sync";

/// The environment a Project process names to run in a production Instance.
pub const PRODUCTION: &str = "production";

const GIB: u64 = 1024 * 1024 * 1024;

/// instance.clone: checks the candidate, then makes the volume and upstream file and publishes the Route.
pub async fn clone(state: AppState, id: i64) -> JobResult {
    let res = clone_phases(&state, id).await;
    let next = if res.is_ok() {
        status::ACTIVE
    } else {
        status::FAILED
    };
    idb::set_status(id, next, Utc::now())
        .await
        .map_err(db_err)?;
    match res {
        Ok(out) => Ok(out),
        Err(e) => match withdraw_routes(&state, id, false).await {
            Ok(()) => Err(e),
            Err(w) => Err(format!("{e}; withdrawing the Route also failed: {w}")),
        },
    }
}

async fn clone_phases(state: &AppState, id: i64) -> JobResult {
    let started = Instant::now();
    let (i, _) = load(id).await?;
    let candidate_id = i
        .candidate_instance_id
        .ok_or("instance.clone: the Instance has no candidate")?;
    let candidate = idb::get(candidate_id)
        .await
        .map_err(db_err)?
        .ok_or("instance.candidate_unavailable: the candidate Instance was removed")?;
    require_online(state, &candidate.node).await?;
    require_online(state, &i.node).await?;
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
        return Err(
            "instance.clone_source_dirty: the candidate's workspace has uncommitted changes".into(),
        );
    }
    let branch = source["branch"]
        .as_str()
        .ok_or("instance.clone_source_detached: the candidate's workspace is on no branch")?;
    let commit = source["commit"]
        .as_str()
        .ok_or("instance.clone_source_empty: the candidate's workspace has no commit")?;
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
    Ok(json!({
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

/// The release's plan, as the node's `instance.deploy` and `instance.rollback` take it. Its `environment` is a secret.
async fn plan(
    state: &AppState,
    i: &Instance,
    p: &Project,
    commit: &str,
    prepared: &jobs::Prepared,
    schedules: &[Value],
) -> Result<Value, String> {
    let operation = current_operation()
        .ok_or("a release runs inside an Operation")?
        .to_string();
    let routes: Vec<Value> = rdb::for_instance(i.id)
        .await
        .map_err(db_err)?
        .into_iter()
        .map(|r| json!({"domain": r.domain, "publication": r.publication}))
        .collect();
    let root =
        web_root(i, p).ok_or("deployment.not_ready: a production Instance serves web pages")?;
    let app = application(i, p);
    let laravel = p.kind == "laravel-app";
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
        "source_token": crate::github::source_token(&state.github_api, p, crate::github::Access::Read)
            .await?
            .map(|t| t.token),
        "branch": i.deployment_branch(),
        "routes": routes,
        "health_path": if laravel { "/up" } else { "/" },
        "application": app,
        "web": {"root": root, "application": app},
        "shared_paths": shared,
        "environment": render_env(&i.environment),
        "steps": before.into_iter().map(step).collect::<Vec<_>>(),
        "after_steps": after.into_iter().map(step).collect::<Vec<_>>(),
        "processes": jobs::instance_params(&prepared.records),
        "schedules": schedules,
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
        environment: PRODUCTION.into(),
        application: application(i, p),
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
    // The first release builds the commit the clone took; later ones the named commit, else the branch's head, which the
    // Gateway reads (Orbit's `RemoteBranchHeads`).
    let commit = match (commit, &i.release_live) {
        (Some(c), _) => c,
        (None, None) => i
            .starting_commit
            .clone()
            .ok_or("deployment.selection_invalid: the Instance has no commit to deploy")?,
        (None, Some(_)) => {
            let branch = i
                .deployment_branch()
                .ok_or("deployment_config.unavailable: the Instance has no deployment branch")?;
            crate::source::head(&state.github_api, p, branch)
                .await
                .map_err(|e| format!("source: {e}"))?
        }
    };
    super::deployments::resolved(&commit).await?;
    if [&i.release_live, &i.release_old].contains(&&Some(commit.clone())) {
        return Err(format!(
            "deployment.selection_invalid: {commit} is already retained as live or old; deploy another commit, or roll back to old"
        ));
    }
    let t = Instant::now();
    let figures = send_action(
        state,
        &i.node,
        action::INSTANCE_CAPACITY_READ,
        json!({"instance_id": i.id}),
    )
    .await?;
    capacity(&figures)?;
    let capacity_secs = secs(t);
    let prepared = jobs::prepare_instance_processes(&target(i, p)).await?;
    let (schedule_records, schedule_defs) = sched::prepare_production_schedules(i, p).await?;
    let params = plan(state, i, p, &commit, &prepared, &schedule_defs).await?;
    let res = send_action(state, &i.node, action::INSTANCE_DEPLOY, params).await;
    finish(
        state,
        i,
        &prepared,
        &schedule_records,
        res,
        started,
        Some(capacity_secs),
    )
    .await
}

/// instance.rollback: the retained `old` serves again. Its history row pauses automatic deployment and blocks the
/// commit it moves away from.
pub async fn rollback(state: AppState, id: i64) -> JobResult {
    let (i, p) = load(id).await?;
    let run = super::deployments::Run {
        instance_id: i.id,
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
    let old = i
        .release_old
        .clone()
        .ok_or("rollback.release_not_retained: the Instance has no retained release")?;
    let prepared = jobs::prepare_instance_processes(&target(&i, &p)).await?;
    let (schedule_records, schedule_defs) = sched::prepare_production_schedules(&i, &p).await?;
    let mut params = plan(state, &i, &p, &old, &prepared, &schedule_defs).await?;
    // A rollback runs no deploy steps.
    params["steps"] = json!([]);
    params["after_steps"] = json!([]);
    let res = send_action(state, &i.node, action::INSTANCE_ROLLBACK, params).await;
    finish(state, &i, &prepared, &schedule_records, res, started, None).await
}

/// env.sync of a production Instance (Orbit's production `env:sync`): the live release gets the `.env` the Gateway
/// renders from the Instance's values, its configuration cache again when it has one and a web server reload; then the
/// Instance's running Processes that restart on deploy restart. The next deploy renders the same `.env`.
pub async fn sync_environment(state: AppState, id: i64) -> JobResult {
    let started = Instant::now();
    let (i, p) = load(id).await?;
    require_online(&state, &i.node).await?;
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
    let out = send_action(
        &state,
        &i.node,
        action::INSTANCE_RELEASE_ENVIRONMENT,
        json!({
            "flavor": "production",
            "instance_id": i.id,
            "application": application(&i, &p),
            "environment": render_env(&i.environment),
            "restart": restart,
        }),
    )
    .await?;
    Ok(json!({
        "instance_id": i.id,
        "live": out["live"],
        "runtime": out["runtime"],
        "restarted": out["restarted"],
        "seconds": secs(started),
    }))
}

/// Records the readback (after success and failure alike), power state, Processes, and Schedules.
async fn finish(
    state: &AppState,
    i: &Instance,
    prepared: &jobs::Prepared,
    schedules: &[Schedule],
    res: JobResult,
    started: Instant,
    capacity_secs: Option<f64>,
) -> JobResult {
    let read = send_action(
        state,
        &i.node,
        action::INSTANCE_RELEASE_READ,
        json!({"instance_id": i.id}),
    )
    .await;
    if let Ok(r) = &read {
        let now = Utc::now();
        let container = r["live"]
            .as_str()
            .map(|sha| format!("instance-{}-{}", i.id, &sha[..sha.len().min(12)]));
        idb::set_release(
            i.id,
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
        .map_err(db_err)?;
        if res.is_ok() {
            // A verified deploy or rollback leaves the new live awake with a fresh idle window.
            idb::set_power_state(i.id, idb::power::AWAKE, now, WakeActivity::Count)
                .await
                .map_err(db_err)?;
            state.wakes.clear_failure(i.id);
            state.hibernation.clear_swap_full(i.id);
        } else if let Some(p) = r["power"]
            .as_str()
            .filter(|p| matches!(*p, idb::power::AWAKE | idb::power::ASLEEP))
        {
            idb::set_power_state(i.id, p, now, WakeActivity::Preserve)
                .await
                .map_err(db_err)?;
        }
    }
    let out = match res {
        Ok(out) => out,
        Err(e) => {
            jobs::record_installed(&prepared.records, None).await?;
            return Err(match read {
                Ok(_) => e,
                Err(r) => {
                    format!("{e}; deployment.selection_unconfirmed: the readback failed too: {r}")
                }
            });
        }
    };
    let read = read.map_err(|e| format!("deployment.selection_unconfirmed: {e}"))?;
    jobs::record_installed(&prepared.records, Some(&out["started"])).await?;
    sched::mark_production_installed(schedules).await?;
    let removed = jobs::finish_removed(&prepared.removing).await?;
    let mut phases = out["phases"].clone();
    if let Some(s) = capacity_secs {
        phases["capacity"] = json!({"state": "done", "seconds": s});
    }
    Ok(json!({
        "instance_id": i.id,
        "action": out["action"],
        "commit": out["commit"],
        "live": read["live"],
        "old": read["old"],
        "address": read["address"],
        "artifact": read["artifact"],
        "drain": out["drain"],
        "best_effort_failed": out["best_effort_failed"],
        "processes_removed": removed,
        "phases": phases,
        "seconds": secs(started),
    }))
}

/// Memory a release container holds: what it needs (its held memory and swap, or its configured limit when larger),
/// what is resident, and what it swapped out. A stopped container holds none and reserves no limit.
fn held(v: &Value) -> Result<(u64, u64, u64), String> {
    if v.is_null() || v["status"] == "Stopped" {
        return Ok((0, 0, 0));
    }
    let resident = v["held"].as_u64().unwrap_or(0);
    let swap = v["swap"].as_u64().unwrap_or(0);
    if resident + swap == 0 {
        return Err(
            "deployment.node_capacity: a running release's memory could not be measured".into(),
        );
    }
    let limit = v["limit"].as_str().map(bytes).transpose()?.unwrap_or(0);
    Ok(((resident + swap).max(limit), resident, swap))
}

/// `8GiB`, `512MiB` or plain bytes, as Incus writes `limits.memory`.
fn bytes(s: &str) -> Result<u64, String> {
    let (n, unit) = s
        .find(|c: char| !c.is_ascii_digit())
        .map_or((s, ""), |at| s.split_at(at));
    let n: u64 = n
        .parse()
        .map_err(|_| format!("deployment.node_capacity: cannot read limits.memory {s}"))?;
    let scale = match unit {
        "" | "B" => 1,
        "KiB" => 1 << 10,
        "MiB" => 1 << 20,
        "GiB" => 1 << 30,
        "TiB" => 1 << 40,
        "kB" => 1000,
        "MB" => 1_000_000,
        "GB" => 1_000_000_000,
        _ => {
            return Err(format!(
                "deployment.node_capacity: cannot read limits.memory {s}"
            ));
        }
    };
    Ok(n * scale)
}

/// Orbit's capacity check before a deploy (`release-container.py`, `capacity_estimate`): live keeps serving while
/// preparation and a candidate run beside it, plus 1 GiB; the pool takes the release plus a tenth of the pool (at least
/// 1 GiB). Preparation stops between deploys (no freeze into swap until slice 6), so no swap is demanded.
fn capacity(f: &Value) -> Result<(), String> {
    let (prep_need, prep_resident, _) = held(&f["preparation"])?;
    let (live_need, live_resident, _) = held(&f["live"])?;
    let working = prep_need.max(live_need);
    let ram =
        (2 * working + live_need.saturating_sub(live_resident) + GIB).saturating_sub(prep_resident);
    let total = f["pool"]["total"].as_u64().unwrap_or(0);
    let used = f["pool"]["used"].as_u64().unwrap_or(0);
    let release = f["live_build_bytes"].as_u64().unwrap_or(0);
    let disk = release + GIB.max(total / 10);
    let available_ram = f["mem_available"].as_u64().unwrap_or(0);
    let available_pool = total.saturating_sub(used);
    if available_ram < ram {
        return Err(format!(
            "deployment.node_capacity: ram needs {ram} bytes, {available_ram} available"
        ));
    }
    if available_pool < disk {
        return Err(format!(
            "deployment.node_capacity: pool needs {disk} bytes, {available_pool} available"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn figures(live: Value, ram_gib: u64) -> Value {
        json!({
            "mem_available": ram_gib * GIB, "swap_free": 0, "swap": false,
            "pool": {"total": 100 * GIB, "used": 50 * GIB},
            "preparation": {"status": "Stopped", "held": 0, "swap": 0, "limit": "8GiB"},
            "live": live, "live_build_bytes": 2 * GIB,
        })
    }

    #[test]
    fn the_first_release_needs_only_the_headroom() {
        capacity(&figures(Value::Null, 2)).unwrap();
        let err = capacity(&figures(Value::Null, 0)).unwrap_err();
        assert!(
            err.starts_with("deployment.node_capacity: ram needs"),
            "{err}"
        );
    }

    /// A running live with an 8 GiB limit reserves it: two working copies beside it, plus 1 GiB, less nothing resident in
    /// stopped preparation, plus what live may still grow to.
    #[test]
    fn a_running_live_reserves_its_limit_for_preparation_and_the_candidate() {
        let live = json!({"status": "Running", "held": GIB, "swap": 0, "limit": "8GiB"});
        // 2 × 8 GiB + (8 − 1) GiB + 1 GiB = 24 GiB.
        capacity(&figures(live.clone(), 24)).unwrap();
        assert!(capacity(&figures(live, 23)).is_err());
        let unmeasured = json!({"status": "Running", "held": 0, "swap": 0, "limit": null});
        assert!(
            capacity(&figures(unmeasured, 64))
                .unwrap_err()
                .contains("could not be measured")
        );
        // A frozen live swapped out to disk has held=0, swap>0; it reserves RAM to thaw (2*8 + 8 + 1 = 25 GiB).
        let frozen = json!({"status": "Frozen", "held": 0, "swap": 512 << 20, "limit": "8GiB"});
        capacity(&figures(frozen.clone(), 25)).unwrap();
        assert!(capacity(&figures(frozen, 24)).is_err());
    }

    #[test]
    fn the_pool_keeps_a_tenth_free_beside_the_release() {
        let mut f = figures(Value::Null, 8);
        f["pool"]["used"] = json!(89 * GIB);
        // 11 GiB free; the release takes 2 GiB and 10 GiB stays free.
        let err = capacity(&f).unwrap_err();
        assert!(
            err.starts_with("deployment.node_capacity: pool needs"),
            "{err}"
        );
        f["pool"]["used"] = json!(88 * GIB);
        capacity(&f).unwrap();
    }

    #[test]
    fn memory_limits_read_as_incus_writes_them() {
        assert_eq!(bytes("8GiB").unwrap(), 8 * GIB);
        assert_eq!(bytes("512MiB").unwrap(), 512 << 20);
        assert_eq!(bytes("1000").unwrap(), 1000);
        assert!(bytes("8 GiB").is_err());
    }
}
