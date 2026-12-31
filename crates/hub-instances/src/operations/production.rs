//! Production Instance Operations. A production Instance runs in release containers on an app-prod node (Orbit's
//! ADR 0263); the node carries out each whole action and the Hub records what it reads back.
//!
//! - `instance.clone`: reads the candidate's branch, commit and workspace status. The node creates the shared volume
//!   and release folder, then the Hub publishes the Route. Caddy answers 503 until the first deploy sets the
//!   upstream through its admin socket.
//! - `instance.deploy`: the capacity check (the node reads its free memory, pool space and what its release containers
//!   really hold; the Hub works out and reserves what the release needs, so parallel deploys on one node cannot
//!   overcommit it), then the whole release (`instance.deploy`, `"flavor": "production"`), then the readback.
//! - `instance.rollback`: the retained `old` serves again (`instance.rollback`), then the readback.
//!
//! The readback (`instance.release_read`) runs after every deploy and rollback, also a failed one, so the Hub
//! records what really serves. A deploy and a rollback open the way to everything the Instance attaches before their first order, and wait
//! there for a node that is about to get strict access; from then until the readback none gets it ([`Given::open`]). The worker node of a split Instance is told too: it keeps the grants of the release that
//! serves and ends the others ([`settle_grants`]).
//!
//! Each release carries the Instance's Processes, Schedules and the access its attachments need, so all of them follow
//! the live container (Orbit's handover).

use crate::operations::JobError;

use std::collections::{BTreeSet, btree_map::Entry};
use std::sync::PoisonError;
use std::time::{Duration, Instant};

use chrono::Utc;
use orbit_proto::action;
use orbit_proto::production::{
    Capacity, ExposedService, HEALTH_PATH, Memory, SettleGrants, SplitCutoverPhase,
    SplitPushTarget, SplitWebAction,
};
use serde_json::{Value, json};

use super::instances::{
    self as ops, application, finish_failed_provision_rollback, load, open_paths, publish_routes,
    render_env, secs, web_plan, web_root,
};
use super::processes as jobs;
use super::schedules;
use super::{
    JobResult, current_operation, db_err, load_step, record_step, require_online, send_action,
    send_step,
};
use crate::firewall::paths;
use crate::locks::{Key, ResourceKind};
use crate::presets;
use crate::split_services::{self, SplitPeers};
use crate::{
    AppState,
    api::routes::published,
    db::{
        capacity::{self as cdb, Held},
        instances::{self as idb, Instance, status},
        projects::Project,
        routes as rdb, websockets as wdb,
    },
};

pub use orbit_hub_core::operations::kinds::ENV_SYNC;
pub use orbit_hub_core::operations::kinds::INSTANCE_CLONE as CLONE;
pub use orbit_hub_core::operations::kinds::INSTANCE_ROLLBACK as ROLLBACK;

/// The environment a Project process names to run in a production Instance.
pub const PRODUCTION: &str = "production";

const MIB: u64 = 1024 * 1024;
const GIB: u64 = 1024 * MIB;
/// Minimum free headroom reserved on the production release pool (128 MiB), so small file-backed
/// pools (such as 1 GiB) stay usable while larger pools reserve 10%.
const MIN_POOL_HEADROOM: u64 = 128 * MIB;
/// RAM headroom reserved on an artifact-receiving web node during a split deploy (256 MiB).
const WEB_RAM_HEADROOM: u64 = 256 * MIB;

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
    if let Some(worker_node) = i.worker_node.as_deref() {
        require_online(state, worker_node).await?;
    }
    // A provisioning Instance refuses an `app-prod` relocation's admission, so none starts while it clones. Should one
    // run anyway, the clone stops before it places anything on a node that is losing its role.
    for node in std::iter::once(i.node.as_str()).chain(i.worker_node.as_deref()) {
        crate::api::refuse_app_prod_relocation(node)
            .await
            .map_err(|e| JobError::coded(e.code, e.message))?;
    }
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
    phases.insert("candidate".into(), done(t.elapsed()));
    let t = Instant::now();
    let create_params = json!({"flavor": "production", "instance_id": i.id});
    let made = if let Some(worker_node) = i.worker_node.as_deref() {
        send_step(
            state,
            worker_node,
            action::INSTANCE_CREATE,
            "create-worker",
            create_params.clone(),
        )
        .await?;
        send_step(
            state,
            &i.node,
            action::INSTANCE_CREATE,
            "create-web",
            create_params,
        )
        .await?
    } else {
        send_action(state, &i.node, action::INSTANCE_CREATE, create_params).await?
    };
    phases.insert("volume".into(), done(t.elapsed()));
    let t = Instant::now();
    let route = publish_routes(state, &i).await?;
    phases.insert("route".into(), done(t.elapsed()));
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

fn done(elapsed: Duration) -> Value {
    orbit_proto::phases::entry(orbit_proto::phases::State::Done, elapsed)
}

/// The Routes a release checks and switches: the Instance's active ones, as Caddy serves them. A Route that failed,
/// is pending, or is being removed serves nothing, so the node neither probes nor switches for it.
pub(crate) async fn release_routes(i: &Instance) -> Result<Vec<Value>, JobError> {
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
    i: &Instance,
    p: &Project,
    commit: &str,
    routes: Vec<Value>,
    prepared: &jobs::InstancePlan,
    access: &Value,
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
            "required": s.required, "inputs": s.inputs})
    };
    let before = release_before_steps(&root, relative, before.into_iter().map(step).collect());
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
        "web": web_plan(&root, &app),
        "shared_paths": shared,
        "environment": render_env(&i.environment),
        "steps": before,
        "after_steps": after.into_iter().map(step).collect::<Vec<_>>(),
        "processes": jobs::instance_params(&prepared.records),
        "schedules": schedules::release_definitions(i, p).await?,
        "access": access,
        "runtime": super::instances::runtime_selection(i).await?,
    }))
}

/// The `before_activation` steps a release runs in preparation: a static panel's build recipe
/// ([`presets::static_build_steps`]) first, then the Instance's own.
fn release_before_steps(root: &str, application_relative: &str, own: Vec<Value>) -> Vec<Value> {
    if !presets::serves_static_build(root) {
        return own;
    }
    let mut steps = presets::static_build_steps(application_relative);
    steps.extend(own);
    steps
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
        node: i.effective_worker_node().to_owned(),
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
    if let Some(worker_node) = i.worker_node.as_deref() {
        require_online(state, worker_node).await?;
    }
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
    // A deploy step, such as a migration, and the new release's first request use what the Instance attaches. The web side dials the services
    // of its worker in the same way, so both nodes are part of it before one of them stops.
    let (split, given, admission) = match i.worker_node.as_deref() {
        Some(worker) => {
            let (split, given, admission) = open_split_deploy(state, i, p, worker).await?;
            (Some(split), given, admission)
        }
        None => {
            let (given, admission) = Given::open(state, i, None).await?;
            (None, given, admission)
        }
    };
    // One admission for the whole release: it quiesces a worker, or prepares a release, and then none of its orders waits for a switch.
    let job = deploy_given(state, i, p, &commit, routes, (given, split), started);
    paths::during(state, admission, Box::pin(job)).await
}

/// The rest of [`deploy`], with the ways to everything that is `given` open.
async fn deploy_given(
    state: &AppState,
    i: &Instance,
    p: &Project,
    commit: &str,
    routes: Vec<Value>,
    (given, split): (Given, Option<SplitWays>),
    started: Instant,
) -> JobResult {
    let operation = current_operation()
        .ok_or("a release runs inside an Operation")?
        .to_string();
    if let Some(split) = split {
        let t = Instant::now();
        reserve_split(state, i, &split.worker, &operation).await?;
        let capacity = t.elapsed();
        let released = release_split(state, i, p, split, &operation, commit, routes, given).await;
        cdb::free(&operation).await.map_err(db_err)?;
        let (prepared, settled, given) = released?;
        return finish(
            state,
            ReleaseFinish {
                instance: i,
                commit,
                prepared: &prepared,
                started,
                capacity: Some(capacity),
                is_rollback: false,
                prefetched_read: settled.prefetched_read,
                worker_activated: settled.worker_activated,
                given,
            },
            settled.result,
        )
        .await;
    }
    let t = Instant::now();
    reserve(state, i, &operation).await?;
    let capacity = t.elapsed();
    let released = release(state, i, p, commit, routes, given).await;
    // The release ended: its preparation and candidate hold nothing the node's figures do not show.
    cdb::free(&operation).await.map_err(db_err)?;
    let (prepared, res, given) = released?;
    finish(
        state,
        ReleaseFinish {
            instance: i,
            commit,
            prepared: &prepared,
            started,
            capacity: Some(capacity),
            is_rollback: false,
            prefetched_read: None,
            worker_activated: None,
            given,
        },
        res,
    )
    .await
}

/// Dual-node capacity check and reservation for a split deploy: locks both nodes in deterministic
/// sorted name order, applies [`need_build`] on `worker_node` and [`need_web`] on web `i.node`,
/// and reserves both only once both pass admission.
async fn reserve_split(
    state: &AppState,
    i: &Instance,
    worker_node: &str,
    operation: &str,
) -> Result<(), JobError> {
    let mut lock_nodes = [i.node.as_str(), worker_node];
    lock_nodes.sort_unstable();
    let _locks = state
        .locks
        .claim(
            lock_nodes
                .into_iter()
                .map(|n| Key::new(ResourceKind::Capacity, n)),
            None,
        )
        .await
        .map_err(|_| "the capacity lock was not taken")?;

    let worker_raw = send_step(
        state,
        worker_node,
        action::INSTANCE_CAPACITY_READ,
        "capacity-worker",
        json!({"instance_id": i.id}),
    )
    .await?;
    let web_raw = send_step(
        state,
        &i.node,
        action::INSTANCE_CAPACITY_READ,
        "capacity-web",
        json!({"instance_id": i.id}),
    )
    .await?;

    let worker_existing = cdb::of_node(operation, worker_node).await.map_err(db_err)?;
    let web_existing = cdb::of_node(operation, &i.node).await.map_err(db_err)?;

    let worker_held = if worker_existing.is_none() {
        let figures: Capacity = serde_json::from_value(worker_raw).map_err(|e| {
            JobError::coded(
                "deployment.node_capacity",
                format_args!("invalid worker node measurements: {e}"),
            )
        })?;
        let need = need_build(&figures)?;
        let others = cdb::others(worker_node, operation).await.map_err(db_err)?;
        admit(&need, others)?;
        Some(Held {
            ram: need.ram.saturating_sub(GIB),
            pool: need.disk,
        })
    } else {
        None
    };

    let web_held = if web_existing.is_none() {
        let figures: Capacity = serde_json::from_value(web_raw).map_err(|e| {
            JobError::coded(
                "deployment.node_capacity",
                format_args!("invalid web node measurements: {e}"),
            )
        })?;
        let need = need_web(&figures)?;
        let others = cdb::others(&i.node, operation).await.map_err(db_err)?;
        admit(&need, others)?;
        Some(Held {
            ram: need.ram.saturating_sub(WEB_RAM_HEADROOM),
            pool: need.disk,
        })
    } else {
        None
    };

    let now = Utc::now();
    if let Some(held) = worker_held {
        cdb::reserve(operation, worker_node, i.id, held, now)
            .await
            .map_err(db_err)?;
    }
    if let Some(held) = web_held {
        cdb::reserve(operation, &i.node, i.id, held, now)
            .await
            .map_err(db_err)?;
    }
    Ok(())
}

/// Shared release fields common to split worker/web deploys and rollbacks.
struct SplitReleaseSpec {
    app: String,
    web_root: String,
    shared_paths: Vec<String>,
    before_steps: Vec<Value>,
    after_steps: Vec<Value>,
    schedules: Vec<orbit_proto::ScheduleDefinition>,
    runtime: orbit_proto::runtimes::Selection,
}

async fn split_release_spec(i: &Instance, p: &Project) -> Result<SplitReleaseSpec, JobError> {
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
    let shared_paths = match &i.shared_paths {
        Some(paths) => paths.clone(),
        None => default_shared_paths(p, relative),
    };
    let steps = crate::db::steps::deploy_steps(i.id).await.map_err(db_err)?;
    let (before, after): (Vec<_>, Vec<_>) = steps
        .into_iter()
        .partition(|s| s.phase == crate::db::steps::phase::BEFORE);
    let encode_step = |s: crate::db::steps::DeployStep| {
        json!({"name": s.name, "command": s.command, "timeout_seconds": s.timeout_seconds,
            "required": s.required, "inputs": s.inputs})
    };
    let before_steps = release_before_steps(
        &root,
        relative,
        before.into_iter().map(encode_step).collect(),
    );
    let schedules = schedules::release_definitions(i, p).await?;
    let runtime = super::instances::runtime_selection(i).await?;
    Ok(SplitReleaseSpec {
        app,
        web_root: root,
        shared_paths,
        before_steps,
        after_steps: after.into_iter().map(encode_step).collect(),
        schedules,
        runtime,
    })
}

fn started_processes(prepared: &jobs::InstancePlan) -> Value {
    prepared
        .records
        .iter()
        .filter(|p| p.desired_state == jobs::RUNNING)
        .map(|p| json!({"process_id": p.id, "state": "active"}))
        .collect()
}

struct SplitPostWeb<'a> {
    action: SplitWebAction,
    instance: &'a Instance,
    worker_node: &'a str,
    operation: &'a str,
    commit: &'a str,
    exposed_services: &'a [ExposedService],
    previous_work: &'a Value,
    units: &'a Value,
    activate_step: &'a str,
    abort_step: &'a str,
}

struct SplitSettled {
    result: JobResult,
    prefetched_read: Option<JobResult>,
    worker_activated: Option<bool>,
}

impl SplitSettled {
    fn failed(err: JobError) -> Self {
        Self {
            result: Err(err),
            prefetched_read: None,
            worker_activated: Some(false),
        }
    }
}

/// Settles `worker_node` after `web-deploy` or `web-rollback` finishes, inside
/// [`super::cancel::settling`] so cancellation cannot interrupt cutover or abort mid-flight.
///
/// When web returns `Err`, reads web's actual live state first:
/// - If web already switched to `commit`, rolls forward with `ActivateCandidate` (never aborts)
///   while still surfacing `web_err` (annotated if activation also failed).
/// - If web did not switch, safely runs `AbortCandidate` to restore quiesced worker units.
/// - If web readback itself fails, refuses to abort blindly and annotates `web_err` with
///   `deployment.selection_unconfirmed` and the readback error.
async fn settle_split_worker_after_web(
    state: &AppState,
    ctx: SplitPostWeb<'_>,
    web_res: JobResult,
    on_success: impl FnOnce(Value) -> Value,
) -> SplitSettled {
    let activate = || {
        super::cancel::settling(send_step(
            state,
            ctx.worker_node,
            action::INSTANCE_SPLIT_WORKER_CUTOVER,
            ctx.activate_step,
            json!({
                "phase": SplitCutoverPhase::ActivateCandidate,
                "instance_id": ctx.instance.id,
                "commit": ctx.commit,
                "previous": ctx.instance.release_live,
                "operation": ctx.operation,
                "exposed_services": ctx.exposed_services,
                "units": ctx.units,
            }),
        ))
    };

    match web_res {
        Ok(web_out) => match activate().await {
            Ok(_) => SplitSettled {
                result: Ok(on_success(web_out)),
                prefetched_read: None,
                worker_activated: Some(true),
            },
            Err(activate_err) => SplitSettled {
                result: Err(activate_err.map_message(|text| {
                    format!(
                        "web switched to {} but worker activation failed (worker diverged): {text}",
                        ctx.commit
                    )
                })),
                prefetched_read: None,
                worker_activated: Some(false),
            },
        },
        Err(web_err) => {
            let web_read = super::cancel::settling(send_action(
                state,
                &ctx.instance.node,
                action::INSTANCE_RELEASE_READ,
                json!({"instance_id": ctx.instance.id}),
            ))
            .await;

            match &web_read {
                Ok(read_val) if read_val["live"].as_str() == Some(ctx.commit) => {
                    // Web already committed to `commit`: roll worker forward instead of aborting.
                    match activate().await {
                        Ok(_) => SplitSettled {
                            result: Err(web_err),
                            prefetched_read: Some(web_read),
                            worker_activated: Some(true),
                        },
                        Err(activate_err) => {
                            let combined = web_err.map_message(|text| {
                                format!(
                                    "{text}; web switched to {} but worker activation failed too (worker diverged): {activate_err}",
                                    ctx.commit
                                )
                            });
                            SplitSettled {
                                result: Err(combined),
                                prefetched_read: Some(web_read),
                                worker_activated: Some(false),
                            }
                        }
                    }
                }
                Ok(_) => {
                    // Web readback confirmed web did not switch: safely abort worker candidate.
                    let abort_res = super::cancel::settling(send_step(
                        state,
                        ctx.worker_node,
                        action::INSTANCE_SPLIT_WORKER_CUTOVER,
                        ctx.abort_step,
                        json!({
                            "phase": SplitCutoverPhase::AbortCandidate,
                            "instance_id": ctx.instance.id,
                            "commit": ctx.commit,
                            "previous": ctx.instance.release_live,
                            "operation": ctx.operation,
                            "action": ctx.action,
                            "exposed_services": ctx.exposed_services,
                            "previous_work": ctx.previous_work,
                        }),
                    ))
                    .await;
                    let combined = match abort_res {
                        Ok(_) => web_err,
                        Err(abort_err) => {
                            let label = match ctx.action {
                                SplitWebAction::Deploy => "candidate",
                                SplitWebAction::Rollback => "rollback",
                            };
                            web_err.map_message(|text| {
                                format!("{text}; worker {label} abort failed too: {abort_err}")
                            })
                        }
                    };
                    SplitSettled {
                        result: Err(combined),
                        prefetched_read: Some(web_read),
                        worker_activated: Some(false),
                    }
                }
                Err(read_err) => {
                    // Web state is unknown: refuse to abort worker blindly to avoid split-brain.
                    let code = if web_err.code() == orbit_proto::rpc::CANCELLED
                        || web_err.code() == orbit_proto::ACTION_FAILED
                    {
                        "deployment.selection_unconfirmed"
                    } else {
                        web_err.code()
                    }
                    .to_owned();
                    let combined = web_err
                        .map_message(|text| {
                            format!(
                                "{text}; deployment.selection_unconfirmed: web readback failed, refusing blind worker abort: {read_err}"
                            )
                        })
                        .with_code(code);
                    SplitSettled {
                        result: Err(combined),
                        prefetched_read: Some(web_read),
                        worker_activated: Some(false),
                    }
                }
            }
        }
    }
}

/// Converges Incus peer trust between `worker_node` (client) and web node `web_node` (HTTPS server), with the order
/// steps `steps` (identity, trust). Answers where the worker pushes the staged web workspace volume.
pub(crate) async fn converge_peer_trust(
    state: &AppState,
    worker_node: &str,
    web_node: &str,
    peers: &SplitPeers,
    steps: (&str, &str),
) -> Result<SplitPushTarget, JobError> {
    let identity = send_step(
        state,
        worker_node,
        action::INCUS_PEER_CLIENT_IDENTITY,
        steps.0,
        json!({}),
    )
    .await?;
    let client_cert_pem = identity["certificate_pem"].as_str().ok_or_else(|| {
        JobError::coded(
            "deployment.peer_unreachable",
            "worker node returned no Incus peer client certificate",
        )
    })?;
    let trust = send_step(
        state,
        web_node,
        action::INCUS_PEER_TRUST_ENSURE,
        steps.1,
        json!({
            "bind_address": format!("{}:{}", peers.web_peer_v4, peers.web_incus_port),
            "peer_source_ip": peers.worker_peer_v4.to_string(),
            "client_name": format!("orbit-peer-{worker_node}"),
            "client_cert_pem": client_cert_pem,
        }),
    )
    .await?;
    let server_cert_pem = trust["server_cert_pem"].as_str().ok_or_else(|| {
        JobError::coded(
            "deployment.peer_unreachable",
            "web node returned no Incus peer server certificate",
        )
    })?;
    let server_cert_fingerprint = trust["server_cert_fingerprint"].as_str().ok_or_else(|| {
        JobError::coded(
            "deployment.peer_unreachable",
            "web node returned no Incus peer server fingerprint",
        )
    })?;
    let releases_name = format!("{}-releases", state.name_prefix);
    Ok(SplitPushTarget {
        target_base_url: format!("https://{}:{}", peers.web_peer_v4, peers.web_incus_port),
        target_project: releases_name.clone(),
        target_pool: releases_name,
        server_cert_pem: server_cert_pem.to_owned(),
        server_cert_fingerprint: server_cert_fingerprint.to_owned(),
    })
}

/// Settles the grants of split Instance `id` on `worker` by `live`, the release that its web node really serves: the one a
/// readback of `web_node` just named, or none. A worker whose agent keeps no such grants is not asked. A failure is no failure of the
/// release: the grants stay open and unsettled, and the worker's next report brings the Hub back to them
/// ([`settle_reported_grants`]).
async fn settle_grants(
    state: &AppState,
    id: i64,
    (web_node, worker): (Option<&str>, &str),
    live: Option<&str>,
    order: String,
) {
    let known = state.node_states.known_roles(worker);
    if !known.supports(orbit_proto::FIREWALL_GRANTS_CAPABILITY) {
        return;
    }
    let settled = async {
        let web_peer = match web_node {
            Some(web_node) => {
                let peers = split_services::resolve_split_peers(web_node, worker).await?;
                Some(peers.web_peer_v4)
            }
            None => None,
        };
        let params = SettleGrants {
            phase: SplitCutoverPhase::SettleGrants,
            instance_id: u64::try_from(id).map_err(|_| "the Instance id is negative")?,
            live: live.map(str::to_owned),
            web_peer,
        };
        let kind = action::INSTANCE_SPLIT_WORKER_CUTOVER;
        crate::operations::send_order(state, worker, kind, json!(params), order).await
    };
    if let Err(error) = super::cancel::settling(settled).await {
        tracing::warn!(instance = id, worker, %error, "the worker's grants stay unsettled until its next report");
    }
}

/// [`settle_grants`] after a split web transfer or its rollback, from what `web_node` serves now, as the steps
/// `<step>-read` and `<step>-settle` of the current Operation.
pub(crate) async fn settle_rebind(
    state: &AppState,
    id: i64,
    web_node: &str,
    worker: &str,
    step: &str,
) {
    let (kind, params) = (action::INSTANCE_RELEASE_READ, json!({"instance_id": id}));
    let read_step = format!("{step}-read");
    let read = send_step(state, web_node, kind, &read_step, params);
    match super::cancel::settling(read).await {
        Ok(read) => {
            let kind = action::INSTANCE_SPLIT_WORKER_CUTOVER;
            let order = crate::operations::step_order_id(kind, &format!("{step}-settle"));
            let nodes = (Some(web_node), worker);
            settle_grants(state, id, nodes, read["live"].as_str(), order).await;
        }
        Err(error) => {
            tracing::warn!(instance = id, web_node, %error, "the worker's grants stay unsettled until its next report");
        }
    }
}

/// How long the Hub waits after one try to settle an Instance's grants before a report starts the next. A node reports
/// more often than that.
const SETTLE_AGAIN: Duration = Duration::from_secs(60);

/// Settles what `worker` reports as unsettled: an Operation was interrupted before it could, its order was lost, or the
/// worker took the grants over from an earlier agent. An Operation that still runs settles its own Instance at its end, and
/// none can start in between.
pub fn settle_reported_grants(state: AppState, worker: String, instances: BTreeSet<u64>) {
    settle_reported_at(&state, &worker, instances, Instant::now());
}

/// [`settle_reported_grants`] for a report that arrives at `now`.
pub(crate) fn settle_reported_at(
    state: &AppState,
    worker: &str,
    instances: BTreeSet<u64>,
    now: Instant,
) {
    for id in instances {
        let key = Key::new(ResourceKind::Instance, id.to_string());
        let Ok(claim) = state.locks.try_claim([key]) else {
            continue;
        };
        {
            let mut tried = state
                .grants_tried
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            tried.retain(|_, at| now.saturating_duration_since(*at) < SETTLE_AGAIN);
            match tried.entry((worker.to_owned(), id)) {
                // The time counts from the try, not from the reports since.
                Entry::Occupied(_) => continue,
                Entry::Vacant(first) => first.insert(now),
            };
        }
        let (state, worker) = (state.clone(), worker.to_owned());
        laravel::task::spawn(async move {
            let _claim = claim;
            if let Err(error) = settle_reported(&state, &worker, id).await {
                tracing::warn!(instance = id, %worker, %error, "the worker's grants stay unsettled until a later report");
            }
        });
    }
}

async fn settle_reported(state: &AppState, worker: &str, id: u64) -> Result<(), JobError> {
    let id = i64::try_from(id).map_err(|_| "the Instance id is out of range")?;
    let order = |what: &str| format!("grants-{what}-{}", uuid::Uuid::new_v4());
    // An Instance that is gone, or runs its work elsewhere, serves nothing from this worker.
    let web_node = idb::get(id)
        .await
        .map_err(db_err)?
        .filter(|i| i.worker_node.as_deref() == Some(worker))
        .map(|i| i.node);
    let live = match &web_node {
        Some(web_node) => {
            let kind = action::INSTANCE_RELEASE_READ;
            let params = json!({"instance_id": id});
            let read = crate::operations::send_order(state, web_node, kind, params, order("read"));
            read.await?["live"].as_str().map(str::to_owned)
        }
        None => None,
    };
    let nodes = (web_node.as_deref(), worker);
    settle_grants(state, id, nodes, live.as_deref(), order("settle")).await;
    Ok(())
}

/// Executes a 4-stage split deploy across `worker_node` and web `i.node`.
#[expect(
    clippy::too_many_arguments,
    reason = "internal split deploy stage orchestrator"
)]
async fn release_split(
    state: &AppState,
    i: &Instance,
    p: &Project,
    split: SplitWays,
    operation: &str,
    commit: &str,
    routes: Vec<Value>,
    mut given: Given,
) -> Result<(jobs::InstancePlan, SplitSettled, Given), JobError> {
    let worker_node = split.worker.as_str();
    let peers = split.peers;
    // The worker's preparation is the first order that needs either node ready.
    let nodes = [worker_node, &i.node];
    let kind = action::INSTANCE_SPLIT_WORKER_PREPARE;
    let order = crate::operations::step_order_id(kind, "worker-prepare");
    crate::operations::ensure_runtimes(state, &nodes, (worker_node, &order)).await?;

    let source_token =
        crate::github::source_token(&state.github_api, p, crate::github::Access::Read)
            .await?
            .map(|t| t.token);

    let push_target = converge_peer_trust(
        state,
        worker_node,
        &i.node,
        &peers,
        ("peer-identity", "peer-trust"),
    )
    .await?;

    let prepared = jobs::plan_instance_processes(&target(i, p)).await?;
    let built_plan: Result<_, JobError> = async {
        let spec = split_release_spec(i, p).await?;
        let (exposed_services, again) = settle_services(state, i, &split, &prepared).await?;
        let web_env = split_services::web_environment(
            &i.environment,
            i.id,
            &state.domain_suffix,
            peers.worker_peer_v4,
            &exposed_services,
        );
        let worker_env = super::attach::environment_on(i, worker_node)
            .await
            .map_err(db_err)?;
        Ok((spec, exposed_services, again, web_env, worker_env))
    }
    .await;

    let (spec, exposed_services, again, web_env, worker_env) = match built_plan {
        Ok(v) => v,
        Err(e) => {
            jobs::abandon_instance_plan(&prepared).await?;
            return Err(e);
        }
    };
    // What the web side gets is what was opened last.
    given = again.unwrap_or(given);
    given.doubt(i).await.map_err(db_err)?;

    let worker_prepare_params = json!({
        "flavor": "production",
        "instance_id": i.id,
        "instance_name": i.name,
        "operation": operation,
        "commit": commit,
        "expected_live": i.release_live,
        "repository_url": p.repository_url,
        "source_token": source_token,
        "branch": i.deployment_branch(),
        "application": spec.app,
        "shared_paths": spec.shared_paths,
        "environment": render_env(&worker_env),
        "steps": spec.before_steps,
        "processes": jobs::instance_params(&prepared.records),
        "schedules": spec.schedules,
        "access": given.worker,
        "runtime": spec.runtime,
        "push_target": push_target,
        "exposed_services": exposed_services,
    });

    // Stage 1: build + clone worker + pre-warm SSR/NW + stage & push Btrfs workspace volume.
    let worker_prep = match send_step(
        state,
        worker_node,
        action::INSTANCE_SPLIT_WORKER_PREPARE,
        "worker-prepare",
        worker_prepare_params,
    )
    .await
    {
        Ok(out) => out,
        Err(e) => return Ok((prepared, SplitSettled::failed(e), given)),
    };

    let staging_volume = worker_prep["staging_volume"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| format!("workspace-stage-{}", i.id));
    let snapshot = worker_prep["snapshot"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| commit[..commit.len().min(12)].to_owned());
    let artifact = worker_prep["artifact"].as_str().map(str::to_owned);
    let build_bytes = worker_prep["build_bytes"].as_u64().unwrap_or(0);
    let worker_units = worker_prep["units"].clone();

    // Stage 2: quiesce previous worker's timers & non-exposed Processes while keeping old SSR alive.
    let quiesced = match send_step(
        state,
        worker_node,
        action::INSTANCE_SPLIT_WORKER_CUTOVER,
        "worker-quiesce",
        json!({
            "phase": SplitCutoverPhase::QuiescePrevious,
            "instance_id": i.id,
            "commit": commit,
            "previous": i.release_live,
            "operation": operation,
        }),
    )
    .await
    {
        Ok(out) => out,
        Err(e) => {
            let abort_res = super::cancel::settling(send_step(
                state,
                worker_node,
                action::INSTANCE_SPLIT_WORKER_CUTOVER,
                "worker-abort",
                json!({
                    "phase": SplitCutoverPhase::AbortCandidate,
                    "instance_id": i.id,
                    "commit": commit,
                    "previous": i.release_live,
                    "operation": operation,
                    "action": SplitWebAction::Deploy,
                    "exposed_services": exposed_services,
                }),
            ))
            .await;
            let combined = match abort_res {
                Ok(_) => e,
                Err(abort_err) => e.map_message(|text| {
                    format!("{text}; worker candidate abort failed too: {abort_err}")
                }),
            };
            return Ok((prepared, SplitSettled::failed(combined), given));
        }
    };
    let previous_work = quiesced["previous_work"].clone();

    // Stage 3: materialize & switch web release container on web `i.node`.
    let web_params = json!({
        "action": SplitWebAction::Deploy,
        "flavor": "production",
        "instance_id": i.id,
        "instance_name": i.name,
        "operation": operation,
        "commit": commit,
        "expected_live": i.release_live,
        "staging_volume": staging_volume,
        "snapshot": snapshot,
        "artifact": artifact,
        "build_bytes": build_bytes,
        "routes": routes,
        "health_path": HEALTH_PATH,
        "application": spec.app,
        "web": web_plan(&spec.web_root, &spec.app),
        "shared_paths": spec.shared_paths,
        "environment": render_env(&web_env),
        "after_steps": spec.after_steps,
        "access": given.web,
        "runtime": spec.runtime,
    });
    let web_res = send_step(
        state,
        &i.node,
        action::INSTANCE_SPLIT_WEB_DEPLOY,
        "web-deploy",
        web_params,
    )
    .await;

    // Stage 4: settle worker cutover (activate if web committed, abort only if web did not switch).
    let settled = settle_split_worker_after_web(
        state,
        SplitPostWeb {
            action: SplitWebAction::Deploy,
            instance: i,
            worker_node,
            operation,
            commit,
            exposed_services: &exposed_services,
            previous_work: &previous_work,
            units: &worker_units,
            activate_step: "worker-activate",
            abort_step: "worker-abort",
        },
        web_res,
        |web_out| {
            let mut best_effort: Vec<Value> = worker_prep["best_effort_failed"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            if let Some(web_failed) = web_out["best_effort_failed"].as_array() {
                best_effort.extend(web_failed.iter().cloned());
            }
            json!({
                "action": "deploy",
                "commit": commit,
                "artifact": web_out["artifact"],
                "address": web_out["address"],
                "previous": i.release_live,
                "started": started_processes(&prepared),
                "best_effort_failed": best_effort,
                "phases": {
                    "worker": worker_prep["phases"],
                    "web": web_out["phases"],
                },
            })
        },
    )
    .await;
    Ok((prepared, settled, given))
}

/// The deploy's release on the node, once its capacity is reserved.
async fn release(
    state: &AppState,
    i: &Instance,
    p: &Project,
    commit: &str,
    routes: Vec<Value>,
    given: Given,
) -> Result<(jobs::InstancePlan, JobResult, Given), JobError> {
    // The node serves the release's PHP and Bun minors before its preparation container records them.
    let order = crate::operations::next_order_id(action::INSTANCE_DEPLOY);
    crate::operations::ensure_runtimes(state, &[&i.node], (&i.node, &order)).await?;
    // Only a deploy fetches, so only a deploy mints: a rollback never asks GitHub. Before the Processes are prepared, so
    // a failed mint leaves none behind.
    let source_token =
        crate::github::source_token(&state.github_api, p, crate::github::Access::Read)
            .await?
            .map(|t| t.token);
    let prepared = jobs::plan_instance_processes(&target(i, p)).await?;
    let mut params = match plan(i, p, commit, routes, &prepared, &given.web).await {
        Ok(params) => params,
        Err(e) => {
            jobs::abandon_instance_plan(&prepared).await?;
            return Err(e);
        }
    };
    params["source_token"] = json!(source_token);
    given.doubt(i).await.map_err(db_err)?;
    let res = send_action(state, &i.node, action::INSTANCE_DEPLOY, params).await;
    Ok((prepared, res, given))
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
    if cdb::of_node(operation, &i.node)
        .await
        .map_err(db_err)?
        .is_some()
    {
        return Ok(());
    }
    let figures = serde_json::from_value(figures).map_err(|e| {
        JobError::coded(
            "deployment.node_capacity",
            format_args!("invalid node measurements: {e}"),
        )
    })?;
    let need = need_build(&figures)?;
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
    if let Some(worker_node) = i.worker_node.as_deref() {
        require_online(state, worker_node).await?;
    }
    let old = i.release_old.clone().ok_or_else(|| {
        JobError::coded(
            "rollback.release_not_retained",
            "the Instance has no retained release",
        )
    })?;
    let routes = release_routes(&i).await?;
    let split = match i.worker_node.as_deref() {
        Some(worker) => Some(SplitWays::of_rollback(state, &i, worker).await?),
        None => None,
    };
    // The retained release comes back with the access of today.
    let (given, admission) = Given::open(state, &i, split.as_ref()).await?;
    let job = roll_back_given(state, &i, &p, &old, routes, (given, split), started);
    paths::during(state, admission, Box::pin(job)).await
}

/// The rest of [`roll_back`], with the ways to everything that is `given` open.
async fn roll_back_given(
    state: &AppState,
    i: &Instance,
    p: &Project,
    old: &str,
    routes: Vec<Value>,
    (given, split): (Given, Option<SplitWays>),
    started: Instant,
) -> JobResult {
    if let Some(split) = split {
        return roll_back_split(state, i, p, &split, old, routes, given, started).await;
    }
    let prepared = jobs::plan_instance_processes(&target(i, p)).await?;
    let mut params = match plan(i, p, old, routes, &prepared, &given.web).await {
        Ok(params) => params,
        Err(e) => {
            jobs::abandon_instance_plan(&prepared).await?;
            return Err(e);
        }
    };
    // A rollback runs no deploy steps.
    params["steps"] = json!([]);
    params["after_steps"] = json!([]);
    given.doubt(i).await.map_err(db_err)?;
    let res = send_action(state, &i.node, action::INSTANCE_ROLLBACK, params).await;
    finish(
        state,
        ReleaseFinish {
            instance: i,
            commit: old,
            prepared: &prepared,
            started,
            capacity: None,
            is_rollback: true,
            prefetched_read: None,
            worker_activated: None,
            given,
        },
        res,
    )
    .await
}

/// Paired zero-transfer rollback across `worker_node` and web `i.node`.
#[expect(
    clippy::too_many_arguments,
    reason = "internal split rollback orchestrator"
)]
async fn roll_back_split(
    state: &AppState,
    i: &Instance,
    p: &Project,
    split: &SplitWays,
    old: &str,
    routes: Vec<Value>,
    given: Given,
    started: Instant,
) -> JobResult {
    let operation = current_operation()
        .ok_or("a release runs inside an Operation")?
        .to_string();
    let (worker_node, peers) = (split.worker.as_str(), split.peers);
    let prepared = jobs::plan_instance_processes(&target(i, p)).await?;
    let spec = match split_release_spec(i, p).await {
        Ok(spec) => spec,
        Err(e) => {
            jobs::abandon_instance_plan(&prepared).await?;
            return Err(e);
        }
    };

    // The retained worker comes back with the listener of its own time, which no record tells.
    let attached = wdb::target(i.id).await.map_err(db_err)?.is_some();
    let given = Given {
        worker: None,
        ..given
    };
    given.doubt(i).await.map_err(db_err)?;
    if attached {
        wdb::doubt(i.id, wdb::Side::Worker, &wdb::Binding::Unresolved)
            .await
            .map_err(db_err)?;
    }

    // Stage 1: wake retained old worker, ensure its proxy devices + LAN rules, pre-warm its
    // SSR/Nightwatch, and quiesce current live worker's non-exposed work.
    let worker_prep = match send_step(
        state,
        worker_node,
        action::INSTANCE_SPLIT_WORKER_CUTOVER,
        "worker-rollback-prepare",
        json!({
            "phase": SplitCutoverPhase::RollbackPrepare,
            "instance_id": i.id,
            "commit": old,
            "previous": i.release_live,
            "operation": operation,
        }),
    )
    .await
    {
        Ok(out) => out,
        Err(e) => {
            let abort_res = super::cancel::settling(send_step(
                state,
                worker_node,
                action::INSTANCE_SPLIT_WORKER_CUTOVER,
                "worker-rollback-abort",
                json!({
                    "phase": SplitCutoverPhase::AbortCandidate,
                    "instance_id": i.id,
                    "commit": old,
                    "previous": i.release_live,
                    "operation": operation,
                    "action": SplitWebAction::Rollback,
                }),
            ))
            .await;
            let combined = match abort_res {
                Ok(_) => e,
                Err(abort_err) => e.map_message(|text| {
                    format!("{text}; worker rollback abort failed too: {abort_err}")
                }),
            };
            return finish(
                state,
                ReleaseFinish {
                    instance: i,
                    commit: old,
                    prepared: &prepared,
                    started,
                    capacity: None,
                    is_rollback: true,
                    prefetched_read: None,
                    worker_activated: Some(false),
                    given,
                },
                Err(combined),
            )
            .await;
        }
    };

    let old_exposed: Vec<ExposedService> =
        match worker_prep.get("exposed_services").filter(|v| !v.is_null()) {
            Some(raw) => serde_json::from_value(raw.clone()).map_err(|e| {
                JobError::coded(
                    "deployment.selection_invalid",
                    format_args!("invalid worker rollback exposed_services: {e}"),
                )
            })?,
            None => Vec::new(),
        };
    let previous_work = worker_prep["previous_work"].clone();
    let old_units = worker_prep["units"].clone();

    let web_access = split_services::merge_web_access(
        given.web.clone(),
        i.id,
        &state.domain_suffix,
        peers.worker_peer_v4,
        &old_exposed,
    );
    let web_env = split_services::web_environment(
        &i.environment,
        i.id,
        &state.domain_suffix,
        peers.worker_peer_v4,
        &old_exposed,
    );

    // Stage 2: wake & switch retained old web container with zero volume transfer.
    let web_params = json!({
        "action": SplitWebAction::Rollback,
        "flavor": "production",
        "instance_id": i.id,
        "instance_name": i.name,
        "operation": operation,
        "commit": old,
        "expected_live": i.release_live,
        "routes": routes,
        "health_path": HEALTH_PATH,
        "application": spec.app,
        "web": web_plan(&spec.web_root, &spec.app),
        "shared_paths": spec.shared_paths,
        "environment": render_env(&web_env),
        "after_steps": [],
        "access": web_access,
        "runtime": spec.runtime,
    });
    let web_res = send_step(
        state,
        &i.node,
        action::INSTANCE_SPLIT_WEB_DEPLOY,
        "web-rollback",
        web_params,
    )
    .await;

    // Stage 3: settle worker rollback cutover (activate if web committed, abort only if web did not switch).
    let settled = settle_split_worker_after_web(
        state,
        SplitPostWeb {
            action: SplitWebAction::Rollback,
            instance: i,
            worker_node,
            operation: &operation,
            commit: old,
            exposed_services: &old_exposed,
            previous_work: &previous_work,
            units: &old_units,
            activate_step: "worker-rollback-activate",
            abort_step: "worker-rollback-abort",
        },
        web_res,
        |web_out| {
            json!({
                "action": "rollback",
                "commit": old,
                "artifact": web_out["artifact"],
                "address": web_out["address"],
                "previous": i.release_live,
                "started": started_processes(&prepared),
                "best_effort_failed": [],
                "phases": {"web": web_out["phases"]},
            })
        },
    )
    .await;

    // Stage 4: the woken worker gets the access of today, as the web side did with its switch.
    if attached && settled.worker_activated == Some(true) {
        wdb::replaced(i.id, wdb::Side::Worker)
            .await
            .map_err(db_err)?;
        let step = "worker-rollback-access";
        let refreshed = super::attach::refresh_worker(state, i, worker_node, step);
        if let Err(error) = super::cancel::settling(refreshed).await {
            // The release serves all the same. The side stays unresolved until a later change reaches the worker.
            tracing::warn!(instance = i.id, node = %worker_node, code = error.code(), %error, "the worker that a rollback woke did not confirm its access");
        }
    }

    finish(
        state,
        ReleaseFinish {
            instance: i,
            commit: old,
            prepared: &prepared,
            started,
            capacity: None,
            is_rollback: true,
            prefetched_read: settled.prefetched_read,
            worker_activated: settled.worker_activated,
            given,
        },
        settled.result,
    )
    .await
}

pub use orbit_hub_core::operations::environment::sync_environment;

struct ReleaseFinish<'a> {
    instance: &'a Instance,
    /// The commit the release action switches to.
    commit: &'a str,
    prepared: &'a jobs::InstancePlan,
    started: Instant,
    capacity: Option<Duration>,
    is_rollback: bool,
    /// Pre-fetched web readback from split recovery so `finish` does not repeat a readback
    /// (or double-wait an unreachable web node) when web was not touched afterwards.
    prefetched_read: Option<JobResult>,
    /// For split releases: `Some(true)` once `ActivateCandidate` succeeded on `worker_node`,
    /// `Some(false)` if worker activation did not succeed (preventing false `Installed` process
    /// state on worker divergence), and `None` for single-node releases.
    worker_activated: Option<bool>,
    given: Given,
}

/// What the two nodes of a split Instance are about to reach of each other by a release. It is read before the first order that changes
/// something, as the release will have it.
#[derive(Clone)]
struct SplitWays {
    worker: String,
    peers: SplitPeers,
    services: Vec<ExposedService>,
    /// Where those of an old release can be, when the worker's agent does not tell them.
    untold: Vec<u16>,
    pushes: bool,
}

/// The services that the worker of a split deploy was told to expose, once all their ways were open. From then on a Hub that starts again
/// goes on with them, whatever the Project defines by then: the worker may have stopped for them.
const STEP_SPLIT_SERVICES: &str = "split.services";

/// The ways of a split deploy, open. The definitions of its Processes can change while this waits for a switch to strict access. So it
/// plans again after each try, and only an answer about what is planned by then counts.
async fn open_split_deploy(
    state: &AppState,
    i: &Instance,
    p: &Project,
    worker: &str,
) -> Result<(SplitWays, Given, Option<paths::Admission>), JobError> {
    let live = live_services(state, i, worker).await?;
    let mut split = SplitWays::of_deploy(state, i, p, worker, &live).await?;
    loop {
        let opened = Given::open(state, i, Some(&split)).await;
        let now = SplitWays::of_deploy(state, i, p, worker, &live).await?;
        if now.reaches_the_same(&split) {
            let (given, admission) = opened?;
            return Ok((split, given, admission));
        }
        // Whoever waits for a switch again must not be admitted anywhere.
        drop(opened);
        split = now;
    }
}

/// The services that the worker gets with the `prepared` Processes, which nobody's definition changes any more. When they are others than
/// those that `split` was opened for, this opens the ways to them, and answers the access of both sides with that too: an operator's deny
/// still ends the release before the worker hears of it.
async fn settle_services(
    state: &AppState,
    i: &Instance,
    split: &SplitWays,
    prepared: &jobs::InstancePlan,
) -> Result<(Vec<ExposedService>, Option<Given>), JobError> {
    if let Some(told) = told_services().await? {
        return Ok((told, None));
    }
    let live = live_services(state, i, &split.worker).await?;
    let services = planned_services(state, i, &prepared.records, &split.peers, &live);
    let settled = SplitWays {
        services,
        ..split.clone()
    };
    let given = if settled.reaches_the_same(split) {
        None
    } else {
        // The admission of the whole release lasts, and covers both nodes.
        let (given, _admission) = Given::open(state, i, Some(&settled)).await?;
        Some(given)
    };
    super::record_step(STEP_SPLIT_SERVICES, &json!(settled.services)).await?;
    Ok((settled.services, given))
}

async fn told_services() -> Result<Option<Vec<ExposedService>>, JobError> {
    let told = super::load_step(STEP_SPLIT_SERVICES).await?;
    let told = told.map(serde_json::from_value).transpose();
    Ok(told.map_err(|e| format!("read the recorded worker services: {e}"))?)
}

impl SplitWays {
    /// Whether both lead over the same ports at the same addresses. The ids of Processes that are only planned differ each time.
    fn reaches_the_same(&self, other: &Self) -> bool {
        let ports =
            |ways: &Self| -> Vec<u16> { ways.services.iter().map(|s| s.host_port).collect() };
        self.peers == other.peers && ports(self) == ports(other)
    }

    async fn of_deploy(
        state: &AppState,
        i: &Instance,
        p: &Project,
        worker: &str,
        live: &[ExposedService],
    ) -> Result<Self, JobError> {
        let peers = split_services::resolve_split_peers(&i.node, worker).await?;
        let services = match told_services().await? {
            Some(told) => told,
            None => {
                let processes = jobs::expected_instance_processes(&target(i, p)).await?;
                planned_services(state, i, &processes, &peers, live)
            }
        };
        Ok(Self {
            services,
            untold: Vec::new(),
            worker: worker.to_owned(),
            peers,
            pushes: true,
        })
    }

    async fn of_rollback(state: &AppState, i: &Instance, worker: &str) -> Result<Self, JobError> {
        let peers = split_services::resolve_split_peers(&i.node, worker).await?;
        let step = Some("worker-rollback-read");
        let services = split_services::read_worker_services(state, i.id, worker, step).await?;
        Ok(Self {
            worker: worker.to_owned(),
            peers,
            untold: match services.old {
                Some(_) => Vec::new(),
                None => split_services::possible_ports(i.id),
            },
            services: services.old.unwrap_or_default(),
            pushes: false,
        })
    }
}

/// What the live release of `worker` exposes, read once for each release of the Instance.
async fn live_services(
    state: &AppState,
    i: &Instance,
    worker: &str,
) -> Result<Vec<ExposedService>, JobError> {
    if i.release_live.is_none() {
        return Ok(Vec::new());
    }
    split_services::read_worker_exposed_services(state, i.id, worker, Some("worker-read")).await
}

/// What the next release of the worker exposes with `processes`, beside the `live` one.
fn planned_services(
    state: &AppState,
    i: &Instance,
    processes: &[crate::db::processes::Process],
    peers: &SplitPeers,
    live: &[ExposedService],
) -> Vec<ExposedService> {
    split_services::plan_exposed_services(
        i.id,
        &state.name_prefix,
        processes,
        &i.environment,
        peers.worker_peer_v4,
        Some(peers.web_peer_v4),
        split_services::next_slot(i.id, live),
    )
}

/// The access a release gives to its new containers.
struct Given {
    web: Value,
    /// None for an Instance without a worker node, and for a worker that a rollback wakes ([`super::attach::refresh_worker`]).
    worker: Option<Value>,
}

impl Given {
    /// The access of each side from what the Instance attaches now, with the way to all of it open, and with what the two nodes of a
    /// `split` one reach of each other. This comes before the
    /// first order of the release to either node: while one of the nodes on the way is about to get strict access, the release waits
    /// here, with everything still at work. The caller keeps the admission until both nodes have their part.
    async fn open(
        state: &AppState,
        i: &Instance,
        split: Option<&SplitWays>,
    ) -> Result<(Self, Option<paths::Admission>), JobError> {
        let access = async |node: &str| {
            super::attach::current_access_for_node(i, node, &state.domain_suffix)
                .await
                .map_err(db_err)
        };
        let mut given = Self {
            web: access(&i.node).await?,
            worker: match i.worker_node.as_deref() {
                Some(node) => Some(access(node).await?),
                None => None,
            },
        };
        let ways = split.map(|split| split_services::PeerWays {
            web_node: &i.node,
            worker_node: &split.worker,
            peers: &split.peers,
            services: &split.services,
            untold: &split.untold,
            pushes: split.pushes,
        });
        if let Some(split) = split {
            given.web = split_services::merge_web_access(
                given.web,
                i.id,
                &state.domain_suffix,
                split.peers.worker_peer_v4,
                &split.services,
            );
        }
        let push = ways.and_then(|ways| ways.to_web());
        let pushed = json!({"endpoints": push.iter().map(|to| {
            json!({"address": to.address, "port": to.port})
        }).collect::<Vec<_>>()});
        let mut sides = Vec::new();
        for (side, node, access) in given.sides(i) {
            let owners = super::attach::endpoint_nodes(i, node).await;
            let mut owners = owners.map_err(db_err)?;
            let mut untold = Vec::new();
            if let (wdb::Side::Web, Some(ways)) = (side, ways) {
                owners.extend(ways.to_worker());
                untold = ways.may_be_on_worker();
            }
            sides.push(ops::Side {
                node,
                access,
                owners,
                untold,
            });
        }
        if let (Some(push), Some(ways)) = (push, ways) {
            sides.push(ops::Side {
                node: ways.worker_node,
                access: &pushed,
                owners: vec![push],
                untold: Vec::new(),
            });
        }
        let worker: Vec<&str> = ways.iter().map(|ways| ways.worker_node).collect();
        let admission = open_paths(state, &sides, &worker).await?;
        Ok((given, admission))
    }

    fn sides<'a>(
        &'a self,
        i: &'a Instance,
    ) -> impl Iterator<Item = (wdb::Side, &'a str, &'a Value)> {
        let worker = i.worker_node.as_deref().zip(self.worker.as_ref());
        std::iter::once((wdb::Side::Web, i.node.as_str(), &self.web))
            .chain(worker.map(|(node, access)| (wdb::Side::Worker, node, access)))
    }

    /// Records, before the first order of the release, which websocket listener each side may have from then on.
    async fn doubt(&self, i: &Instance) -> crate::db::Result<()> {
        for (side, node, access) in self.sides(i) {
            super::attach::doubt_listener(i.id, side, node, access).await?;
        }
        Ok(())
    }
}

/// Records the websocket listener that each side of the release has, which `serves` now or surely does not. While neither is
/// known, and for a worker whose activation failed on the way, the doubt from before the release stays.
async fn settle_listeners(ctx: &ReleaseFinish<'_>, serves: Option<bool>) -> crate::db::Result<()> {
    let i = ctx.instance;
    match serves {
        Some(true) => {
            for (side, node, access) in ctx.given.sides(i) {
                if side == wdb::Side::Web || ctx.worker_activated == Some(true) {
                    super::attach::bind_listener(i.id, side, node, access).await?;
                }
            }
        }
        // The release before it still serves, with what it had.
        Some(false) => {
            wdb::keep(i.id, wdb::Side::Web).await?;
            if ctx.worker_activated != Some(true) {
                wdb::keep(i.id, wdb::Side::Worker).await?;
            }
        }
        None => {}
    }
    Ok(())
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
async fn finish(state: &AppState, mut ctx: ReleaseFinish<'_>, res: JobResult) -> JobResult {
    let read = match ctx.prefetched_read.take() {
        Some(read) => read,
        None => {
            super::cancel::settling(send_action(
                state,
                &ctx.instance.node,
                action::INSTANCE_RELEASE_READ,
                json!({"instance_id": ctx.instance.id}),
            ))
            .await
        }
    };
    let outcome = match &res {
        Ok(out) => jobs::Outcome::Installed(&out["started"]),
        Err(_) => {
            // A failure before the switch leaves the previous release serving with its units; one after it (a
            // required after-activation step, or the cleanup) leaves the new release serving with the units it
            // checked. For split releases whose worker activation failed after web switched, Processes live on
            // `worker_node`, so keep their state `Unchanged` rather than hiding worker divergence.
            let switched = read
                .as_ref()
                .is_ok_and(|r| r["live"].as_str() == Some(ctx.commit));
            let worker_ok = ctx.worker_activated.unwrap_or(true);
            if switched && worker_ok {
                jobs::Outcome::Installed(&Value::Null)
            } else {
                jobs::Outcome::Unchanged
            }
        }
    };
    let instance_id = ctx.instance.id;
    let read_ok = read.as_ref().ok();
    // Without the readback, a release that says it succeeded serves too.
    let serves = match read_ok {
        Some(read) => Some(read["live"].as_str() == Some(ctx.commit)),
        None => res.is_ok().then_some(true),
    };
    let removed = crate::db::transaction(async |_| {
        if let Some(r) = read_ok {
            record_readback(instance_id, r, Utc::now()).await?;
        }
        settle_listeners(&ctx, serves).await?;
        jobs::record_result(ctx.prepared, outcome).await
    })
    .await
    .map_err(db_err)?;
    // Whatever became of the release and of the worker's activation: what the web node serves needs its services.
    if let (Some(worker), Some(read)) = (ctx.instance.worker_node.as_deref(), read_ok) {
        let kind = action::INSTANCE_SPLIT_WORKER_CUTOVER;
        let order = crate::operations::step_order_id(kind, "worker-settle");
        let nodes = (Some(ctx.instance.node.as_str()), worker);
        settle_grants(state, instance_id, nodes, read["live"].as_str(), order).await;
    }
    let out = match res {
        Ok(out) => out,
        Err(e) => {
            return Err(match read {
                Ok(_) => e,
                Err(_) if e.message().contains("deployment.selection_unconfirmed") => e,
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
    purge_edge_caches(state, ctx.instance, ctx.is_rollback).await;
    let mut phases = out["phases"].clone();
    orbit_proto::phases::complete(&mut phases);
    if let Some(capacity) = ctx.capacity {
        phases["capacity"] = done(capacity);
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

/// Best-effort Varnish soft-purge for active edge-cached ingress Routes fronting this production Instance.
/// Runs on every rollback, and on deploys whose Route keeps `edge_cache_purge_on_deploy` enabled.
async fn purge_edge_caches(state: &AppState, instance: &Instance, is_rollback: bool) {
    let mut domains = Vec::new();
    if let Some(domain) = &instance.domain {
        domains.push(domain.clone());
    }
    if let Ok(instance_routes) = rdb::for_instance(instance.id).await {
        for route in instance_routes {
            if route.status == "active" && !domains.contains(&route.domain) {
                domains.push(route.domain);
            }
        }
    }
    let upstreams: Vec<String> = domains
        .iter()
        .flat_map(|d| [format!("https://{d}"), format!("https://{d}:443")])
        .collect();
    let routes = match rdb::edge_cached_for_upstreams(&upstreams).await {
        Ok(routes) => routes,
        Err(error) => {
            tracing::warn!(instance = instance.id, %error, "reading edge-cached routes after release failed");
            return;
        }
    };
    for route in routes {
        if !is_rollback && !route.edge_cache_purge_on_deploy {
            continue;
        }
        if super::online(state, &route.node).await.ok().flatten() != Some(true) {
            tracing::warn!(
                instance = instance.id,
                route = route.id,
                node = %route.node,
                domain = %route.domain,
                "skipping automatic edge-cache purge: ingress node is offline"
            );
            continue;
        }
        let step = format!("edge-cache-purge-{}", route.id);
        let order = orbit_proto::ingress::CachePurge {
            domain: route.domain.clone(),
            keys: Vec::new(),
            soft: true,
        };
        if let Err(error) = super::cancel::settling(send_step(
            state,
            &route.node,
            action::ROUTE_CACHE_PURGE,
            &step,
            json!(order),
        ))
        .await
        {
            tracing::warn!(
                instance = instance.id,
                route = route.id,
                node = %route.node,
                domain = %route.domain,
                %error,
                "best-effort edge-cache purge failed after release"
            );
        }
    }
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
    if resident == 0 && memory.swap == 0 {
        return Err(JobError::coded(
            "deployment.node_capacity",
            "a running release's memory could not be measured",
        ));
    }
    Ok((resident, memory.swap))
}

/// What a deploy needs on its node and what the node has free, in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Need {
    pub ram: u64,
    pub disk: u64,
    pub available_ram: u64,
    pub available_pool: u64,
}

fn pool_need(f: &Capacity) -> u64 {
    let total = f.pool.total;
    let release = f.live_build_bytes.unwrap_or(0);
    release.saturating_add(MIN_POOL_HEADROOM.max(total / 10))
}

/// What a single-node or build-worker release needs before a deploy, from what the node measured:
/// live keeps serving while preparation and a candidate run beside it, each holding what the
/// release really holds (the larger of live's and preparation's resident memory and swap), plus
/// the live release's swapped-out memory and 1 GiB of build headroom. Preparation's resident
/// charge is already out of the node's free memory. The pool takes the release plus a tenth of the
/// pool (at least 128 MiB).
pub fn need_build(f: &Capacity) -> Result<Need, JobError> {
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
    Ok(Need {
        ram,
        disk: pool_need(f),
        available_ram: f.mem_available,
        available_pool: f.pool.total.saturating_sub(f.pool.used),
    })
}

/// What an artifact-receiving web node needs during a split deploy: no preparation or build runs
/// on the web node, only the new candidate alongside the live container, so RAM needs
/// `live_resident + live_swap + 256 MiB` and the pool keeps the `max(128 MiB, 10%)` floor.
pub fn need_web(f: &Capacity) -> Result<Need, JobError> {
    let (live_resident, live_swap) = held(f.live)?;
    let ram = live_resident
        .saturating_add(live_swap)
        .saturating_add(WEB_RAM_HEADROOM);
    Ok(Need {
        ram,
        disk: pool_need(f),
        available_ram: f.mem_available,
        available_pool: f.pool.total.saturating_sub(f.pool.used),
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
    admit(&need_build(f)?, Held::default())
}

#[cfg(test)]
fn capacity_web(f: &Capacity) -> Result<(), JobError> {
    admit(&need_web(f)?, Held::default())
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

    /// The web node lets the worker in once, before the build. That lasts for as long as every order of the Operation may
    /// take, one after the other, whatever way it goes.
    #[test]
    fn the_incus_peer_grant_outlasts_a_split_deploy() {
        let orders = [
            // The runtimes of both nodes.
            action::NODE_CONVERGE,
            action::NODE_CONVERGE,
            action::INSTANCE_CAPACITY_READ,
            action::INSTANCE_CAPACITY_READ,
            action::INCUS_PEER_CLIENT_IDENTITY,
            action::INCUS_PEER_TRUST_ENSURE,
            action::INSTANCE_RELEASE_READ,
            action::INSTANCE_SPLIT_WORKER_PREPARE,
            // To quiesce, activate, abort and settle.
            action::INSTANCE_SPLIT_WORKER_CUTOVER,
            action::INSTANCE_SPLIT_WEB_DEPLOY,
            action::INSTANCE_RELEASE_READ,
            action::INSTANCE_SPLIT_WORKER_CUTOVER,
            action::INSTANCE_SPLIT_WORKER_CUTOVER,
            action::INSTANCE_SPLIT_WORKER_CUTOVER,
        ];
        let limit: Duration = orders.map(crate::operations::action_timeout).iter().sum();
        let grant = orbit_proto::production::INCUS_PEER_GRANT;
        assert!(limit < grant, "{limit:?} {grant:?}");
    }

    /// A static panel's release builds `dist/` from its frozen lockfile before the Instance's own steps and serves it
    /// without PHP; a PHP app's plan is unchanged.
    #[test]
    fn a_static_panel_release_builds_dist_first_and_serves_it_statically() {
        let own = vec![json!({"name": "smoke"})];
        let panel = "/srv/workspace/panels/pull-request/dist";
        let steps = release_before_steps(panel, "panels/pull-request", own.clone());
        let names: Vec<_> = steps.iter().map(|s| s["name"].clone()).collect();
        assert_eq!(names, ["panel-install", "panel-build", "smoke"]);
        assert_eq!(steps[1]["command"], "bun run build");
        assert_eq!(
            web_plan(panel, "/srv/workspace/panels/pull-request"),
            json!({"root": panel, "application": "/srv/workspace/panels/pull-request", "serve": "static"})
        );

        assert_eq!(
            release_before_steps("/srv/workspace/public", "", own.clone()),
            own
        );
        assert_eq!(
            web_plan("/srv/workspace/public", "/srv/workspace")["serve"],
            "php"
        );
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
        let n = need_build(&figures(live, 10)).unwrap();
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
        assert_eq!(need_build(&f).unwrap().ram, 6 * GIB);
        f.live = Some(memory(GIB, 0, 0, 0));
        f.preparation = Some(memory(3 * GIB, 0, 0, 0));
        // 2 × 3 GiB + 1 GiB − 3 GiB already resident.
        assert_eq!(need_build(&f).unwrap().ram, 4 * GIB);
        // A frozen preparation whose non-file resident RAM reclaimed to 0 still counts its swapped memory.
        f.preparation = Some(memory(0, 0, 0, 2 * GIB));
        assert_eq!(need_build(&f).unwrap().ram, 5 * GIB);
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

    #[test]
    fn small_pools_use_128_mib_headroom_floor_and_ten_percent_above_1280_mib() {
        let with_pool = |total: u64, used: u64, release_bytes: Option<u64>| Capacity {
            mem_available: 4 * GIB,
            pool: orbit_proto::production::Pool { total, used },
            preparation: None,
            live: None,
            live_build_bytes: release_bytes,
        };

        // 1 GiB pool: 10% is 102.4 MiB -> clamped to 128 MiB floor (~896 MiB usable).
        let n_1g = need_build(&with_pool(GIB, 0, None)).unwrap();
        assert_eq!(n_1g.disk, 128 * MIB);
        capacity(&with_pool(GIB, 896 * MIB, None)).unwrap();
        let err = capacity(&with_pool(GIB, 896 * MIB + 1, None)).unwrap_err();
        assert!(
            err.message()
                .starts_with("deployment.node_capacity: pool needs"),
            "{err}"
        );
        // 1 GiB pool with a 256 MiB release needs 256 + 128 = 384 MiB free.
        let n_1g_rel = need_build(&with_pool(GIB, 0, Some(256 * MIB))).unwrap();
        assert_eq!(n_1g_rel.disk, 384 * MIB);

        // 5 GiB pool: 10% is 512 MiB (> 128 MiB floor).
        let n_5g = need_build(&with_pool(5 * GIB, 0, None)).unwrap();
        assert_eq!(n_5g.disk, 512 * MIB);
        capacity(&with_pool(5 * GIB, 5 * GIB - 512 * MIB, None)).unwrap();
        capacity(&with_pool(5 * GIB, 5 * GIB - 512 * MIB + 1, None)).unwrap_err();

        // 10 GiB pool: 10% is 1 GiB (unchanged).
        assert_eq!(need_build(&with_pool(10 * GIB, 0, None)).unwrap().disk, GIB);

        // 20 GiB pool: 10% is 2 GiB (unchanged).
        assert_eq!(
            need_build(&with_pool(20 * GIB, 0, None)).unwrap().disk,
            2 * GIB
        );
    }

    #[test]
    fn web_node_admission_fits_small_host_and_rejects_tight_host() {
        // 1.8 GiB / 2 GiB host with 808 MiB MemAvailable and a 160 MiB live web container
        // (plus 64 MiB reclaimable file cache) on a 5 GiB release pool.
        let small_web = Capacity {
            mem_available: 808 * MIB,
            pool: orbit_proto::production::Pool {
                total: 5 * GIB,
                used: 2 * GIB,
            },
            preparation: None,
            live: Some(memory(224 * MIB, 40 * MIB, 24 * MIB, 0)),
            live_build_bytes: Some(256 * MIB),
        };
        let web = need_web(&small_web).unwrap();
        // 160 MiB live resident + 0 swap + 256 MiB web headroom = 416 MiB.
        assert_eq!(web.ram, 416 * MIB);
        // 256 MiB release + 10% of 5 GiB (512 MiB) = 768 MiB.
        assert_eq!(web.disk, 768 * MIB);
        capacity_web(&small_web).unwrap();
        // The same small host would be rejected under full build admission (2×160 MiB + 1 GiB = 1344 MiB).
        assert!(capacity(&small_web).is_err());

        // Live swap is included in the web node working set.
        let mut with_swap = small_web;
        with_swap.live = Some(memory(120 * MIB, 0, 0, 40 * MIB));
        assert_eq!(need_web(&with_swap).unwrap().ram, 416 * MIB);
        capacity_web(&with_swap).unwrap();

        // Tight host (< live + 256 MiB) is rejected cleanly.
        let mut tight = small_web;
        tight.mem_available = 416 * MIB - 1;
        let err = capacity_web(&tight).unwrap_err();
        assert_eq!(
            err.message(),
            format!(
                "deployment.node_capacity: ram needs {} bytes, {} unreserved",
                416 * MIB,
                416 * MIB - 1
            )
        );

        // First deploy on an empty web node needs only 256 MiB RAM headroom + pool floor.
        let first = Capacity {
            mem_available: 256 * MIB,
            pool: orbit_proto::production::Pool {
                total: GIB,
                used: 0,
            },
            preparation: None,
            live: None,
            live_build_bytes: None,
        };
        let n_first = need_web(&first).unwrap();
        assert_eq!(n_first.ram, 256 * MIB);
        assert_eq!(n_first.disk, 128 * MIB);
        capacity_web(&first).unwrap();
    }

    /// Two deploys on one node: the second counts what the first reserved, so together they never overcommit it.
    #[test]
    fn a_second_deploy_counts_the_firsts_reservation() {
        // 4 GiB free; a first release needs 1 GiB of headroom.
        let n = need_build(&figures(None, 4)).unwrap();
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
        let n = need_build(&full).unwrap();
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
