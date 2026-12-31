//! The Instance Operations. Each sends the agent one whole action, as one JetStream order, and records what it answers:
//!
//! - `instance.create`: the Hub records the Instance's Processes, then sends `instance.create`, whose phases make the
//!   container, check out the branch, write `.env`, run the setup steps, install and start FrankenPHP and the Processes,
//!   and for the Project's default take the seed. Then the Instance's Route goes live. A failed create withdraws the
//!   Route. A resent order (after an agent or Hub restart) continues from the last finished phase.
//! - `instance.deploy`: a Project's default moves to its branch's new commit and retakes the seed (`instance.deploy`).
//!   While it runs, clones of the default are refused. A failed deploy keeps the old seed.
//! - `instance.destroy`: the Instance's Routes go from the node's Caddy (`route.caddy_converge`), then `instance.destroy`,
//!   then the records go; its Processes and attachments go with it.
//!
//! A failed create or destroy leaves the Instance `failed`, to destroy and create again.

use crate::api::routes as route_api;
use crate::operations::JobError;

use std::time::{Duration, Instant};

use chrono::Utc;
use orbit_extension::DatabaseCredentialTarget;
use orbit_proto::{
    action,
    phases::{self as timings, Phases, State as PhaseState},
};
use serde_json::{Map, Value, json};

use super::{
    JobResult, cancel, db_err, load_step, record_step, require_online, send_action, send_step,
};
use orbit_hub_core::firewall::{exposures::EndpointNode, paths};
use std::collections::BTreeSet;

use super::attach;
use super::processes as jobs;
use crate::{
    AppState,
    bulk::Carrier,
    db::{
        databases as ddb,
        instances::{self as idb, Instance, status},
        node_services as nsdb,
        projects::Project,
        routes as rdb, websockets as wdb,
    },
};

/// One database to attach as part of `instance.create`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AttachDatabase {
    pub slug: String,
    pub prefix: String,
}

/// One of a default's database attachments, as a copy's `.env` merge needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceAttachment {
    pub prefix: String,
    pub driver: String,
}

/// What a copy's `.env` merge needs from its default: its domain and what it attaches.
#[derive(Debug, Default)]
pub struct SeedSource {
    pub domain: Option<String>,
    /// The default's attached databases (prefix and driver).
    pub attachments: Vec<SourceAttachment>,
    /// Whether the default attaches a websocket app.
    pub websocket: bool,
}

impl SeedSource {
    pub async fn read(default: &Instance) -> crate::db::Result<Self> {
        Ok(Self {
            domain: default.domain.clone(),
            attachments: crate::db::databases::targets(default.id)
                .await?
                .into_iter()
                .map(|t| SourceAttachment {
                    prefix: t.prefix,
                    driver: t.database.driver,
                })
                .collect(),
            websocket: crate::db::websockets::target(default.id).await?.is_some(),
        })
    }

    /// Orbit's seed merge lists (`gw:families/instance/alias_intents/attachments.rs`, `seed_merge`): a copy drops every
    /// key of its default's attachments, and the values of their credentials may not reach it under any key. Valkey
    /// (`driver == "redis"`) uses a numeric database index such as `"0"`, so its `DATABASE` key is dropped but not
    /// guarded; otherwise every `"0"`-valued key in `.env` would be stripped from copies.
    pub fn drop_and_guard(&self) -> (BTreeSet<String>, BTreeSet<String>) {
        let mut drop = BTreeSet::new();
        let mut guard = BTreeSet::new();
        for attachment in &self.attachments {
            let key = |suffix: &str| format!("{}_{suffix}", attachment.prefix);
            drop.extend(
                attach::DATABASE_SUFFIXES
                    .iter()
                    .chain(&["URL"])
                    .map(|s| key(s)),
            );
            guard.extend(["USERNAME", "PASSWORD"].map(key));
            if attachment.driver != "redis" {
                guard.insert(key("DATABASE"));
            }
        }
        if self.websocket {
            drop.extend(attach::REVERB_KEYS.map(str::to_owned));
            guard.insert("REVERB_APP_SECRET".to_owned());
        }
        (drop, guard)
    }
}

/// The names the node merges the render with (Orbit's `cloneKeys`): the Instance owns every key the Hub renders; a
/// copy drops and guards its default's attachment keys, and its values that name its default's domain move to its own.
pub fn merge_names(i: &Instance, source: Option<&SeedSource>) -> Value {
    let (drop, guard) = source.map(SeedSource::drop_and_guard).unwrap_or_default();
    let from: Vec<&String> = source.and_then(|s| s.domain.as_ref()).into_iter().collect();
    let mut own: Vec<_> = i.environment.keys().collect();
    own.sort();
    json!({
        "own": own,
        "drop": drop,
        "guard": guard,
        "hosts": {"from": from, "to": i.domain},
    })
}

const STEP_ROLLBACK_START: &str = "rollback.start";
const STEP_ROLLBACK_DESTROY: &str = "rollback.destroy";
const STEP_ROLLBACK_STATUS: &str = "rollback.status";
const STEP_ROLLBACK_WITHDRAW_ROUTES: &str = "rollback.withdraw_routes";

/// Finishes the rollback of a failed `instance.create` or `instance.clone` (`rollback.start` already recorded):
/// marks the Instance `failed` and withdraws its Routes, skipping any rollback step already recorded. It finishes even
/// when the Operation is cancelled during it ([`cancel::settling`]).
pub(super) async fn finish_failed_provision_rollback(
    state: &AppState,
    id: i64,
    rollback: &Value,
) -> JobResult {
    cancel::settling(provision_rollback(state, id, rollback)).await
}

async fn provision_rollback(state: &AppState, id: i64, rollback: &Value) -> JobResult {
    let error: JobError = serde_json::from_value(rollback.clone())
        .map_err(|e| format!("read the recorded provision failure: {e}"))?;
    // A macOS Instance's VM goes before the Instance is marked failed, so none outlives a failed create. When it cannot
    // go, the create fails with a code that tells the tasks extension the VM may still hold its slot.
    let destroy_failed = destroy_vm_for_rollback(state, id).await.err();
    if load_step(STEP_ROLLBACK_STATUS).await?.is_none() {
        idb::set_status(id, status::FAILED, Utc::now())
            .await
            .map_err(db_err)?;
        record_step(STEP_ROLLBACK_STATUS, &json!({})).await?;
    }
    if load_step(STEP_ROLLBACK_WITHDRAW_ROUTES).await?.is_none() {
        if let Err(w) = withdraw_routes(state, id, false, &Phases::default()).await {
            // A VM that may still run outranks the Route: its slot and Mac depend on this code.
            let code = if destroy_failed.is_some() {
                orbit_proto::instance::INSTANCE_ROLLBACK_DESTROY_FAILED
            } else if error.code() == orbit_proto::rpc::CANCELLED {
                w.code()
            } else {
                error.code()
            }
            .to_owned();
            return Err(error
                .map_message(|text| match destroy_failed {
                    Some(d) => format!(
                        "{text}; destroying the VM also failed: {d}; withdrawing the Route also failed: {w}"
                    ),
                    None => format!("{text}; withdrawing the Route also failed: {w}"),
                })
                .with_code(code));
        }
        record_step(STEP_ROLLBACK_WITHDRAW_ROUTES, &json!({})).await?;
    }
    if let Some(d) = destroy_failed {
        return Err(error
            .map_message(|text| format!("{text}; destroying the VM also failed: {d}"))
            .with_code(orbit_proto::instance::INSTANCE_ROLLBACK_DESTROY_FAILED));
    }
    // The Operation's steps go when it ends, and its public code can hide the cause. Keep what the failure proved, now
    // that its rollback is complete.
    if let Some(operation) = super::current_operation() {
        crate::db::create_failures::record(id, operation, &error)
            .await
            .map_err(db_err)?;
    }
    Err(error)
}

/// Sends a macOS Instance's rollback `instance.destroy` once (`rollback.destroy`); a Linux Instance has none. The agent
/// answers `removed` for a clone already gone, so a VM limit or boot failure that removed its clone destroys again.
async fn destroy_vm_for_rollback(state: &AppState, id: i64) -> Result<(), JobError> {
    if load_step(STEP_ROLLBACK_DESTROY).await?.is_some()
        || idb::vm_template(id).await.map_err(db_err)?.is_none()
    {
        return Ok(());
    }
    let Some(i) = idb::get(id).await.map_err(db_err)? else {
        return Ok(());
    };
    require_online(state, &i.node).await?;
    send_step(
        state,
        &i.node,
        action::INSTANCE_DESTROY,
        "rollback-destroy",
        json!({"instance_id": i.id}),
    )
    .await?;
    record_step(STEP_ROLLBACK_DESTROY, &json!({}))
        .await
        .map_err(JobError::from)
}

const STEP_CREATE_CONTAINER: &str = "create.container";
const STEP_CREATE_ROUTE: &str = "create.route";
const STEP_CREATE_SCHEDULES: &str = "create.schedules";
const STEP_CREATE_SLEEP: &str = "create.sleep";

/// instance.create: makes the container and its checkout, attaches any requested databases (their `.env` keys and
/// container access, as `instance:database:add` writes them) before the setup steps run, starts the Instance, seeds a
/// default without the attachments, installs Schedules, publishes its Route, and puts an eligible authoritative
/// development default to sleep. Every phase is checkpointed in `operation_steps` so a Hub restart resumes where
/// it stopped without repeating completed orders.
pub async fn create(
    state: AppState,
    id: i64,
    seed_archive: Option<Value>,
    databases: Vec<AttachDatabase>,
    files: Option<Vec<orbit_proto::instance::AgentHomeFile>>,
) -> JobResult {
    let mut work = Work::start();
    let operation = super::current_operation();
    tracing::info!(id, ?operation, "create job started");
    if let Some(rollback) = load_step(STEP_ROLLBACK_START).await? {
        return finish_failed_provision_rollback(&state, id, &rollback).await;
    }
    let made = create_phases(
        &state,
        id,
        seed_archive,
        &databases,
        files.as_deref(),
        &mut work,
    )
    .await;
    match made {
        Ok(mut out) => {
            idb::set_status(id, status::ACTIVE, Utc::now())
                .await
                .map_err(db_err)?;
            crate::db::schedules::workflow::record_base_commit(id)
                .await
                .map_err(db_err)?;
            let supports_auto_sleep = load_step(STEP_CREATE_CONTAINER)
                .await?
                .and_then(|saved| saved["automatic_sleep"].as_bool())
                == Some(true);
            // Mixed-version safety: an older agent that did not signal `automatic_sleep: true`
            // ignores automatic sleep guards; skip automatic sleep until the node upgrades.
            if supports_auto_sleep {
                let order = "create-sleep";
                let sleep =
                    auto_sleep_step(&state, id, STEP_CREATE_SLEEP, order, false, &mut work).await?;
                add_sleep(&mut out, &sleep);
                out["seconds"] = json!(work.seconds(&out["phases"]));
            }
            state.catalog_ready.instance(id).await;
            Ok(out)
        }
        // As Orbit: a failed create withdraws the Instance's Route; the record stays for the destroy.
        Err(e) => {
            tracing::info!(
                id,
                ?operation,
                code = e.code(),
                elapsed_ms = work.ms(),
                "create job failed"
            );
            let rollback = json!(e.map_message(|text| orbit_redact::redact_credentials(&text)));
            record_step(STEP_ROLLBACK_START, &rollback).await?;
            finish_failed_provision_rollback(&state, id, &rollback).await
        }
    }
}

/// Marks the Instance's pending Routes active and renders the node's Caddy. Answers the Instance's own domain, if any.
pub(super) async fn publish_routes(
    state: &AppState,
    i: &Instance,
) -> Result<Option<String>, JobError> {
    let routes = rdb::for_instance(i.id).await.map_err(db_err)?;
    let private = |r: &rdb::Route| r.publication == "private";
    let member = routes
        .iter()
        .any(|r| private(r) && matches!(r.status.as_str(), "pending" | "active"))
        .then_some(i.node.as_str());
    let pending: Vec<rdb::Route> = routes
        .into_iter()
        .filter(|r| r.status == "pending")
        .collect();
    if pending.is_empty() {
        let cluster = super::cluster_routes::RouteChanges::lock(state, member).await?;
        cluster.refresh().await?;
        return Ok(None);
    }
    let around = match member {
        Some(_) => route_api::Around::Cluster,
        None => route_api::Around::Nothing,
    };
    let failed = |e: JobError| e.map_message(|text| format!("route: {text}"));
    // Kept until the Router follows, too.
    let held = route_api::hold_publication(state, &i.node, &pending, around);
    let mut held = held.await.map_err(failed)?;
    let published = held.publish(state, &i.node, &pending, "publish").await;
    published.map_err(failed)?;
    crate::db::transaction(async |_| {
        for route in &pending {
            rdb::set_status(route.id, "active", Utc::now()).await?;
        }
        Ok(())
    })
    .await
    .map_err(db_err)?;
    if let Some(cluster) = &held.cluster {
        cluster.refresh().await?;
    }
    Ok(i.domain.clone())
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct WithdrawPlan {
    contact: bool,
    previous: Vec<PreviousRouteStatus>,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct PreviousRouteStatus {
    id: i64,
    status: String,
}

fn withdraw_plan_step(step: &str) -> String {
    format!("{step}.plan")
}

/// The recorded previous status of Route `id` in `plan`, never `removing`.
fn recorded_previous_status<'a>(plan: &'a WithdrawPlan, id: i64, fallback: &'a str) -> &'a str {
    plan.previous
        .iter()
        .find(|p| p.id == id)
        .map(|p| p.status.as_str())
        .filter(|s| *s != "removing")
        .unwrap_or_else(|| {
            if fallback == "removing" {
                "active"
            } else {
                fallback
            }
        })
}

/// Takes the Instance's Routes off its node's Caddy: `failed` after a failed create, so the domain stays reserved for the
/// destroy, and deleted when the Instance goes. Active and removing Routes can still be on Caddy. When none is, or when
/// a failed create's node is offline, the records change without the node, whose next converge drops any site left.
/// The withdraw plan records whether to send a converge and what status to restore on failure. A resumed create uses
/// the same plan. `phases` gets its `caddy` and `cluster` parts.
pub(super) async fn withdraw_routes(
    state: &AppState,
    id: i64,
    delete: bool,
    phases: &Phases,
) -> Result<(), crate::operations::JobError> {
    let (node, routes) = {
        let Some(i) = idb::get(id).await.map_err(db_err)? else {
            return Ok(());
        };
        (i.node, rdb::for_instance(id).await.map_err(db_err)?)
    };
    if routes.is_empty() {
        return Ok(());
    }
    let step = if delete {
        "destroy-withdraw"
    } else {
        "rollback-withdraw"
    };
    let plan_step = withdraw_plan_step(step);
    let plan = match load_step(&plan_step).await? {
        Some(done) => serde_json::from_value::<WithdrawPlan>(done)
            .map_err(|e| format!("route: invalid withdraw plan: {e}"))?,
        None => {
            let contact = if !routes
                .iter()
                .any(|r| matches!(r.status.as_str(), "active" | "removing"))
            {
                false
            } else if delete {
                require_online(state, &node).await?;
                true
            } else {
                super::online(state, &node).await? == Some(true)
            };
            let plan = WithdrawPlan {
                contact,
                previous: routes
                    .iter()
                    .map(|r| PreviousRouteStatus {
                        id: r.id,
                        status: r.status.clone(),
                    })
                    .collect(),
            };
            record_step(
                &plan_step,
                &serde_json::to_value(&plan)
                    .map_err(|e| format!("route: encode withdraw plan: {e}"))?,
            )
            .await?;
            plan
        }
    };
    let member = routes
        .iter()
        .any(|r| r.publication == "private" && matches!(r.status.as_str(), "active" | "removing"))
        .then_some(node.as_str());
    let mut held = route_api::hold_withdrawal(state, member, &node, plan.contact).await?;
    for r in &routes {
        if r.status == "active" {
            rdb::set_status(r.id, "removing", Utc::now())
                .await
                .map_err(db_err)?;
        }
    }
    let res = if plan.contact {
        let converge = held.converge(state, &node, Some(step));
        phases.run_async("caddy", converge).await
    } else {
        Ok(Value::Null)
    };
    if res.is_ok() {
        phases.run_async("cluster", held.cluster.refresh()).await?;
    }
    for r in &routes {
        match (&res, delete) {
            (Ok(_), true) => rdb::delete(r.id).await,
            (Ok(_), false) => rdb::set_status(r.id, "failed", Utc::now()).await,
            (Err(_), _) => {
                let previous = recorded_previous_status(&plan, r.id, &r.status);
                rdb::set_status(r.id, previous, Utc::now()).await
            }
        }
        .map_err(db_err)?;
    }
    res.map(|_| ())
        .map_err(|e| e.map_message(|text| format!("route: {text}")))
}

/// Where the Instance's Processes go, for its create (`for_create`) or a deploy.
async fn process_target(
    i: &Instance,
    p: &Project,
    for_create: bool,
) -> Result<jobs::InstanceTarget, String> {
    // A staged default runs its Processes as the default it will become.
    let staged = crate::db::nested_fleets::instance(i.id)
        .await
        .map_err(|e| e.to_string())?
        == Some(true);
    Ok(process_plan_target(i, p, for_create, staged))
}

fn process_plan_target(
    i: &Instance,
    p: &Project,
    for_create: bool,
    staged: bool,
) -> jobs::InstanceTarget {
    let role = if i.has_own_seed() || staged {
        jobs::InstanceRole::Default
    } else {
        jobs::InstanceRole::Copy
    };
    jobs::InstanceTarget {
        instance_id: i.id,
        node: i.node.clone(),
        project_id: p.id,
        role,
        application: application(i, p),
        clone_source: i.source_instance_id,
        for_create,
    }
}

/// FrankenPHP's root and application folder; none for a Project that serves no web.
/// The PHP and Bun minors Instance `i` runs with: its overrides, else its Project's.
pub async fn runtime_selection(i: &Instance) -> Result<orbit_proto::runtimes::Selection, JobError> {
    idb::selection(i.id)
        .await
        .map_err(db_err)?
        .ok_or_else(|| "the Instance was removed".into())
}

pub fn web(i: &Instance, p: &Project) -> Value {
    serves_web(p)
        .then(|| web_root(i, p))
        .flatten()
        .map_or(Value::Null, |root| web_plan(&root, &application(i, p)))
}

/// The web server settings every plan that carries `web` sends: the web root, the application folder FrankenPHP starts
/// in, and whether it serves a static panel's build output or PHP ([`crate::presets::web_serve`]).
pub fn web_plan(root: &str, application: &str) -> Value {
    json!({"root": root, "application": application, "serve": crate::presets::web_serve(root)})
}

/// The fleet a nested Instance's create and deploy carry: its Project's; none for a plain Instance, whatever its Project
/// says.
pub(super) async fn nested_fleet(
    i: &Instance,
    p: &Project,
) -> Result<Option<orbit_proto::nested_fleet::NestedFleet>, JobError> {
    if crate::db::nested_fleets::instance(i.id)
        .await
        .map_err(db_err)?
        .is_none()
    {
        return Ok(None);
    }
    Ok(crate::db::nested_fleets::get(p.id).await.map_err(db_err)?)
}

/// Where a staged default comes from: its node's `nested_fleet_source` pair, as `{project, instance}`.
async fn stage_source(node: &str) -> Result<Value, JobError> {
    let n = crate::db::get_node(node)
        .await
        .map_err(db_err)?
        .ok_or_else(|| {
            JobError::coded(
                "instance.host_unavailable",
                format_args!("node {node} is gone"),
            )
        })?;
    let source = n.settings.nested_fleet_source.as_deref().ok_or_else(|| {
        JobError::coded(
            "instance.nested_fleet_source_missing",
            format_args!("node {node} names no nested_fleet_source to stage a default from"),
        )
    })?;
    let (project, instance) = source.split_once('/').unwrap_or_default();
    Ok(json!({"project": project, "instance": instance}))
}

/// Hands an uploaded seed archive to `node`, which alone may read it, and answers what carries it there
/// ([`crate::objects::hand_over_seed`]). The upload stays until the create succeeded, so a retry hands it over again.
async fn seed_archive_on_node(
    state: &AppState,
    node: &str,
    archive: &Value,
) -> Result<Carrier, JobError> {
    let name = archive["name"].as_str().ok_or("seed_archive: no name")?;
    crate::objects::hand_over_seed(state, node, name).await
}

async fn create_phases(
    state: &AppState,
    id: i64,
    seed_archive: Option<Value>,
    databases: &[AttachDatabase],
    files: Option<&[orbit_proto::instance::AgentHomeFile]>,
    work: &mut Work,
) -> JobResult {
    let (i, p) = load(id).await?;
    require_online(state, &i.node).await?;
    if let Some(template) = idb::vm_template(id).await.map_err(db_err)? {
        return create_vm(state, &i, template, files, work).await;
    }
    let mut seed_carrier = None;
    let container_step = match load_step(STEP_CREATE_CONTAINER).await? {
        Some(saved) => {
            work.resume(&saved);
            saved
        }
        None => {
            let mut seed_source = None;
            let membership = crate::db::nested_fleets::instance(i.id)
                .await
                .map_err(db_err)?;
            // Only a restricted clone carries files. The agent tells a nested task copy by the same two facts.
            let nested_task = membership == Some(false) && files.is_some();
            let (source, base_branch) = match i.source_instance_id {
                None => (Value::Null, linux_base_branch(&p)),
                Some(src) => {
                    let d = idb::get(src)
                        .await
                        .map_err(db_err)?
                        .ok_or("the default Instance was removed")?;
                    seed_source = Some(SeedSource::read(&d).await.map_err(db_err)?);
                    let policy = if d.is_arm_default() {
                        Some(
                            idb::by_name(i.project_id, idb::DEFAULT)
                                .await
                                .map_err(db_err)?
                                .ok_or("the primary default was removed")?,
                        )
                    } else {
                        None
                    };
                    let base_branch =
                        linux_copy_base_branch(&p, policy.as_ref().unwrap_or(&d), nested_task);
                    let mut source = json!({"instance_id": d.id});
                    if d.node != i.node {
                        source["replica"] = json!(
                            crate::api::instances::replicas::ready(state, &d, &i.node)
                                .await
                                .map_err(|e| JobError::coded(e.code, e.message))?
                        );
                    }
                    let snapshot = d.seed_snapshot.ok_or_else(|| {
                        JobError::coded("instance.default_seed_missing", "the default has no seed")
                    })?;
                    source["snapshot"] = json!(snapshot);
                    (source, base_branch)
                }
            };
            // As Orbit: the Instance's Processes come from its Project processes, as records of its own; a copy's seed units go.
            let steps = idb::setup_steps(p.id).await.map_err(db_err)?;
            let build_commit = if i.is_arm_default() {
                let primary = idb::by_name(i.project_id, idb::DEFAULT)
                    .await
                    .map_err(db_err)?
                    .filter(|primary| {
                        primary.branch == i.branch && primary.status == status::ACTIVE
                    })
                    .ok_or("ARM64 build needs an active default on the same branch")?;
                let commit = primary
                    .seed_commit
                    .filter(|sha| crate::api::instances::valid_commit(sha))
                    .ok_or("The default has no committed seed")?;
                Some(commit)
            } else {
                None
            };
            // The host fetch uses a read grant. The workspace requests its own credentials when needed.
            let source_token =
                crate::github::source_token(&state.github_api, &p, crate::github::Access::Read)
                    .await?
                    .map(|t| t.token);
            let domain = instance_domain(&i).await?;
            let conn = conn_params(&i, &p, domain.as_deref()).await?;
            // The create applies them and runs the setup steps before it answers, so a migration needs the way already.
            let attachments = plan_attachments(state, &i, databases).await?;
            let side = Side {
                node: &i.node,
                access: &attachments.order["access"],
                owners: attachments.nodes.clone(),
                untold: Vec::new(),
            };
            // It publishes the ports of the Instance's Conn Server on its own node, too.
            let _admission = open_paths(state, &[side], &[&i.node]).await?;
            let mut seed_order = seed_archive.clone();
            if let Some(archive) = &mut seed_order {
                let carrier = seed_archive_on_node(state, &i.node, archive).await?;
                if carrier == Carrier::Bulk {
                    archive[Carrier::PARAM] = json!(carrier);
                }
                seed_carrier = Some(carrier);
            }
            // The node serves the Instance's PHP and Bun minors before the container records them.
            let runtime = runtime_selection(&i).await?;
            let order = crate::operations::next_order_id(action::INSTANCE_CREATE);
            crate::operations::ensure_runtimes(state, &[&i.node], (&i.node, &order)).await?;
            let candidate = membership == Some(true);
            let plan = jobs::plan_instance_processes(&process_plan_target(&i, &p, true, candidate))
                .await?;
            let nested = if membership.is_some() {
                crate::db::nested_fleets::get(p.id).await.map_err(db_err)?
            } else {
                None
            };
            let adopt = if candidate {
                Some(stage_source(&i.node).await?)
            } else {
                None
            };
            let params = json!({
                "nested": nested,
                "adopt": adopt,
                "instance_id": i.id,
                "instance_name": i.name,
                "repository_url": p.repository_url,
                "source_token": source_token,
                "branch": i.branch,
                "base_branch": base_branch,
                "build_commit": build_commit,
                "source": source,
                "application": application(&i, &p),
                "environment": {"content": render_env(&i.environment), "merge": merge_names(&i, seed_source.as_ref())},
                "mail": p.mail,
                "mail_target": orbit_hub_core::development_mail::target().await.map_err(db_err)?,
                "steps": steps,
                "web": web(&i, &p),
                "processes": jobs::instance_params(&plan.records),
                "dev_env": {"domain": domain},
                // A staged default takes its seed as the default does.
                "seed": i.has_own_seed() || candidate,
                "php_index": php_index_policy(&i, &p),
                "seed_archive": seed_order,
                "agent_home_files": files,
                "attachments": attachments.order,
                "conn": conn,
                "runtime": runtime,
            });
            let generation = params["source"]["replica"]["generation"]
                .as_str()
                .map(str::to_owned);
            let prep = timings::entry(PhaseState::Done, work.since.elapsed());
            let made = match send_action(state, &i.node, action::INSTANCE_CREATE, params).await {
                Ok(made) => made,
                Err(e) => {
                    if let Some(generation) = generation
                        && matches!(
                            e.code(),
                            "instance.replica_invalid"
                                | "instance.default_seed_unpaired"
                                | "instance.default_seed_moved"
                                | "instance.default_seed_missing"
                        )
                    {
                        crate::db::replicas::invalidate(&i.node, &generation)
                            .await
                            .map_err(db_err)?;
                    }
                    jobs::fail_instance_plan(&plan).await?;
                    return Err(e);
                }
            };
            let units = &made["started"];
            crate::db::transaction(async |_| jobs::apply_instance_plan(&plan, units).await)
                .await
                .map_err(db_err)?;
            let field = |k: &str| {
                made[k]
                    .as_str()
                    .map(str::to_owned)
                    .ok_or(format!("create: the answer has no {k}"))
            };
            let (container, address, branch, commit) = (
                field("container")?,
                field("address")?,
                field("branch")?,
                field("commit")?,
            );
            if let Some(expected) = build_commit
                && (expected != commit || made["seed"]["snapshot"] != format!("seed-{expected}"))
            {
                return Err("The native build did not return the requested seed".into());
            }
            idb::set_container(id, &container, &address, &branch, &commit, Utc::now())
                .await
                .map_err(db_err)?;
            let environment = made["conn"]["environment_id"]
                .as_str()
                .ok_or("create: the answer has no Conn environment id")?;
            crate::db::conn::set_environment_id(id, environment, Utc::now())
                .await
                .map_err(db_err)?;
            if let Some(snapshot) = made["seed"]["snapshot"].as_str() {
                idb::set_seed(id, snapshot, &commit, Utc::now())
                    .await
                    .map_err(db_err)?;
            }
            // The container holds them from here on, also when a later phase fails the create: a retry, the next seed and the
            // copies go by this record. What a failed create left there opens no path (`firewall::exposures`).
            attachments.record(id).await?;
            let mut phases = made["phases"].clone();
            add_phase(&mut phases, "prep", &prep);
            let saved = json!({
                "container": container,
                "address": address,
                "branch": branch,
                "commit": commit,
                "from": made["container_from"],
                "seed": made["seed"]["snapshot"],
                "steps": made["steps"],
                "units": made["units"],
                "processes": made["started"],
                "conn_environment_id": environment,
                "databases": attachments.summaries,
                "mail": made["mail"],
                "phases": phases,
                "elapsed_ms": work.ms(),
                "automatic_sleep": made["automatic_sleep"].as_bool() == Some(true),
            });
            let saved = with_fleet(saved, &made["fleet"]);
            record_step(STEP_CREATE_CONTAINER, &saved).await?;
            saved
        }
    };

    let attached_databases = container_step["databases"]
        .as_array()
        .cloned()
        .unwrap_or_default();

    // The Instance's own Route, reserved at admission, goes live as soon as FrankenPHP answers, before installing
    // disabled Schedule timers. If Schedule installation fails later, the create's rollback withdraws the Route.
    let t = Instant::now();
    let published = load_step(STEP_CREATE_ROUTE).await?;
    let resumed = published.is_some();
    let route = match published {
        Some(saved) => saved.as_str().map(str::to_owned),
        None => {
            let published = publish_routes(state, &i).await?;
            record_step(STEP_CREATE_ROUTE, &json!(published)).await?;
            published
        }
    };
    let route_phase = phase_step(STEP_CREATE_ROUTE, resumed, t.elapsed(), work).await?;

    // As Orbit: the Instance's Schedules come from its Project schedules, timers disabled; the install also removes
    // the Schedules a copy brought from its seed.
    let t = Instant::now();
    let installed = load_step(STEP_CREATE_SCHEDULES).await?;
    let resumed = installed.is_some();
    let schedules = match installed {
        Some(saved) => saved,
        None => {
            super::schedules::install_for_instance(state, &i, &p, STEP_CREATE_SCHEDULES).await?
        }
    };
    let schedules_phase = phase_step(STEP_CREATE_SCHEDULES, resumed, t.elapsed(), work).await?;
    let mut phases = container_step["phases"].clone();
    timings::complete(&mut phases);
    if route.is_some() {
        add_phase(&mut phases, "route", &route_phase);
    }
    add_phase(&mut phases, "schedules", &schedules_phase);
    let out = json!({
        "instance_id": i.id,
        "container": container_step["container"],
        "address": container_step["address"],
        "branch": container_step["branch"],
        "commit": container_step["commit"],
        "from": container_step["from"],
        "seed": container_step["seed"],
        "steps": container_step["steps"],
        "units": container_step["units"],
        "processes": container_step["processes"],
        "databases": attached_databases,
        "mail": container_step["mail"],
        "conn": {"environment_id": container_step["conn_environment_id"], "url": conn_url(id).await?},
        "schedules": schedules["installed"],
        "route": route,
        "phases": phases,
        "seconds": work.seconds(&phases),
    });
    let out = with_fleet(out, &container_step["fleet"]);
    // Keep the upload available for retries until the container result and remaining create phases have succeeded.
    if let Some(name) = seed_archive.as_ref().and_then(|a| a["name"].as_str()) {
        crate::objects::discard_seed(state, seed_carrier, &i.node, name).await;
    }
    Ok(out)
}

/// A macOS Instance: one whole-action `instance.create` order that carries the typed `vm_template` and no `source`.
/// The VM runs Conn Server only, so the create has no Route, Schedule, database or seed phase. The order names the
/// repository, a read-only token for it and the base branch, so the guest checks the Instance's branch out into its
/// workspace. Its one phase is checkpointed, so a Hub restart records the answer of an order that already ran
/// instead of sending it again.
async fn create_vm(
    state: &AppState,
    i: &Instance,
    template: String,
    files: Option<&[orbit_proto::instance::AgentHomeFile]>,
    work: &mut Work,
) -> JobResult {
    let made = match load_step(STEP_CREATE_CONTAINER).await? {
        Some(saved) => {
            work.resume(&saved);
            saved
        }
        None => {
            let p = project_by_id(i.project_id).await?;
            let params = vm_create_params(state, i, &p, template, files).await?;
            let prep = timings::entry(PhaseState::Done, work.since.elapsed());
            let made = send_action(state, &i.node, action::INSTANCE_CREATE, params).await?;
            let answer = VmAnswer::read(&made, i)?;
            idb::set_vm(
                i.id,
                &answer.container,
                answer.address.as_deref(),
                &answer.branch,
                answer.commit.as_str(),
                Utc::now(),
            )
            .await
            .map_err(db_err)?;
            crate::db::conn::set_environment_id(i.id, &answer.environment, Utc::now())
                .await
                .map_err(db_err)?;
            let mut phases = made["phases"].clone();
            add_phase(&mut phases, "prep", &prep);
            let saved = json!({
                "container": answer.container,
                "address": answer.address,
                "branch": answer.branch,
                "commit": answer.commit.as_str(),
                "conn_environment_id": answer.environment,
                "phases": phases,
                "elapsed_ms": work.ms(),
            });
            record_step(STEP_CREATE_CONTAINER, &saved).await?;
            saved
        }
    };
    let mut phases = made["phases"].clone();
    timings::complete(&mut phases);
    Ok(json!({
        "instance_id": i.id,
        "container": made["container"],
        "address": made["address"],
        "branch": made["branch"],
        "commit": made["commit"],
        "conn": {"environment_id": made["conn_environment_id"], "url": conn_url(i.id).await?},
        "phases": phases,
        "seconds": work.seconds(&phases),
    }))
}

/// A Linux copy starts a new branch at the fetched Project default when available.
fn linux_base_branch(p: &Project) -> Option<&str> {
    p.default_branch
        .as_deref()
        .filter(|b| orbit_proto::is_valid_branch(b))
}

/// The base branch a copy of default `d` sends. A nested task copy (`nested_task`) always starts at the Project's default
/// branch, so it holds a blocker's merge at once: its inner fleet stays the seed's, whatever it checks out, and needs no
/// published build of the newer head. Any other copy sends none, so a new branch starts at the seed's commit, when `d`
/// deploys the default branch automatically behind a merge check: it never jumps past that check, even on a replica.
fn linux_copy_base_branch<'a>(p: &'a Project, d: &Instance, nested_task: bool) -> Option<&'a str> {
    let mut base_branch = linux_base_branch(p);
    if nested_task {
        return base_branch;
    }
    let gate = d.auto_deploy.merge_check.as_deref();
    if d.project_id == p.id
        && d.is_default()
        && d.auto_deploy.enabled
        && gate.is_some_and(|s| !s.trim().is_empty())
        && d.branch.as_deref() == base_branch
        && let Some(c) = d.seed_commit.as_deref()
        && crate::api::instances::valid_commit(c)
        && d.seed_snapshot.as_deref() == Some(&format!("seed-{c}"))
    {
        base_branch = None;
    }
    base_branch
}

/// The params of a macOS `instance.create` order. `source_token` is a secret: it goes in the sealed order only.
async fn vm_create_params(
    state: &AppState,
    i: &Instance,
    p: &Project,
    template: String,
    files: Option<&[orbit_proto::instance::AgentHomeFile]>,
) -> Result<Value, JobError> {
    let repository_url = p
        .repository_identity
        .as_deref()
        .filter(|identity| identity.starts_with("github.com/"))
        .and_then(|identity| crate::github::repository::Repository::parse(identity).ok())
        .map(|r| r.https_url())
        .ok_or_else(|| {
            JobError::coded(
                "project.repository_required",
                "a macOS Instance checks out a github.com repository, and the Project has none",
            )
        })?;
    let base_branch = p.default_branch.as_deref().filter(|b| !b.is_empty()).ok_or_else(|| {
        JobError::coded(
            "validation.failed",
            "project: a macOS Instance branches from the Project's default_branch, and the Project has none",
        )
    })?;
    let source_token =
        crate::github::source_token(&state.github_api, p, crate::github::Access::Read)
            .await?
            .map(|t| t.token);
    // A Mac outside the task pool gets no template refresh, so its template needs no evidence.
    let pooled = crate::operations::load_node(&i.node)
        .await?
        .is_some_and(|node| node.settings.task_instances == Some(true));
    let approval = crate::db::provider_approval::load().await.map_err(db_err)?;
    let verified_clis = approval.template_digest().filter(|_| pooled);
    Ok(json!({
        "instance_id": i.id,
        "instance_name": i.name,
        "branch": i.branch,
        "vm_template": orbit_proto::instance::VmTemplate {
            name: template,
            provider_clis: verified_clis,
        },
        "repository_url": repository_url,
        "source_token": source_token,
        "base_branch": base_branch,
        "agent_home_files": files,
        "conn": conn_params(i, p, instance_domain(i).await?.as_deref()).await?,
        "remote_control": remote_control_params(state, i).await?,
    }))
}

/// The `remote_control` order of a macOS create: the Remote Control port reserved with the Instance and the Hub's
/// public key, which the agent writes into the guest. None for a VM whose record has no such port.
async fn remote_control_params(
    state: &AppState,
    i: &Instance,
) -> Result<Option<orbit_proto::remote_control::CreateParam>, JobError> {
    Ok(crate::db::conn::get(i.id)
        .await
        .map_err(db_err)?
        .and_then(|conn| state.nats_keys.remote_control_create_param(&conn)))
}

/// What a macOS `instance.create` answers: the clone, its optional NAT address, the checked-out branch and commit, and
/// the guest's Conn environment.
#[derive(Debug)]
struct VmAnswer {
    container: String,
    address: Option<String>,
    branch: String,
    commit: orbit_proto::instance_check::Commit,
    environment: String,
}

impl VmAnswer {
    /// Reads the answer; one without `container`, `conn.environment_id` or a full commit SHA fails the create.
    fn read(made: &Value, i: &Instance) -> Result<Self, JobError> {
        let invalid = |what: &str| {
            JobError::coded(
                "instance.create_answer_invalid",
                format_args!("the macOS create answer has no {what}"),
            )
        };
        let text = |v: &Value| v.as_str().filter(|s| !s.is_empty()).map(str::to_owned);
        let address = match &made["address"] {
            Value::Null => None,
            Value::String(address) if !address.is_empty() => Some(address.clone()),
            _ => return Err(invalid("valid address")),
        };
        Ok(Self {
            container: text(&made["container"]).ok_or_else(|| invalid("container"))?,
            address,
            branch: text(&made["branch"])
                .or_else(|| i.branch.clone())
                .ok_or_else(|| invalid("branch"))?,
            commit: made["commit"]
                .as_str()
                .and_then(orbit_proto::instance_check::Commit::parse)
                .ok_or_else(|| invalid("full Git commit SHA"))?,
            environment: text(&made["conn"]["environment_id"])
                .ok_or_else(|| invalid("Conn environment id"))?,
        })
    }
}

/// What `instance.create` attaches, read and checked before its order.
struct Attachments {
    /// The order's `attachments`: every key to write in `.env` and the container's whole access; null for none.
    /// Secrets.
    order: Value,
    /// What the Hub stores once the node made the container: each attachment and the `.env` values.
    targets: Vec<(String, i64, ddb::Network)>,
    values: Map<String, Value>,
    /// The nodes behind the endpoints of the order's access.
    nodes: Vec<EndpointNode>,
    /// One summary per attachment, key names only.
    summaries: Vec<Value>,
}

impl Attachments {
    /// Records the attachments and stores their values in one transaction, as `instance:database:add` does. A repeat
    /// changes nothing. One that is in use already is not this create's, and stays when the create fails.
    async fn record(&self, id: i64) -> Result<(), String> {
        if self.targets.is_empty() {
            return Ok(());
        }
        crate::db::transaction(async |_| {
            let now = Utc::now();
            let used = ddb::targets_in_use(id).await?;
            for target in self.targets.iter().filter(|target| !used.contains(target)) {
                let (prefix, connection_id, network) = target;
                ddb::set_target_network(id, prefix, *connection_id, *network, now).await?;
            }
            let mut env = idb::get(id)
                .await?
                .ok_or_else(|| laravel::Error::msg(format!("instance {id} was removed")))?
                .environment;
            env.extend(self.values.clone());
            idb::set_environment(id, &env, now).await
        })
        .await
        .map_err(db_err)?;
        let targets: Vec<_> = self
            .targets
            .iter()
            .map(|(_, connection_id, _)| DatabaseCredentialTarget::Owner {
                connection_id: *connection_id,
            })
            .collect();
        crate::extensions::database_credentials_changed(&targets).await;
        Ok(())
    }
}

/// Reads each database the create attaches and its server, and works out what the node writes before the setup steps:
/// each database's keys in `.env` and the container's access to everything attached. That is each of `databases`, and what a
/// container that is there already has on record, from an earlier try of the create or from before a failed removal: every
/// database under a prefix that `databases` does not name, on the network it was attached over, and every Node Process. The
/// node has to know of those too, to give them access and to keep them out of the seed.
async fn plan_attachments(
    state: &AppState,
    i: &Instance,
    databases: &[AttachDatabase],
) -> Result<Attachments, JobError> {
    let mut out = Attachments {
        order: Value::Null,
        targets: Vec::new(),
        values: Map::new(),
        nodes: Vec::new(),
        summaries: Vec::new(),
    };
    // A create attaches over WireGuard.
    let mut databases: Vec<_> = databases
        .iter()
        .map(|spec| (spec.clone(), ddb::Network::Wireguard))
        .collect();
    for target in ddb::targets(i.id).await.map_err(db_err)? {
        match databases
            .iter_mut()
            .find(|(spec, _)| spec.prefix == target.prefix)
        {
            Some((spec, network)) if spec.slug == target.database.slug => *network = target.network,
            // Another database takes its place.
            Some(_) => {}
            None => {
                let spec = AttachDatabase {
                    slug: target.database.slug,
                    prefix: target.prefix,
                };
                databases.push((spec, target.network));
            }
        }
    }
    let services = nsdb::list(i.id).await.map_err(db_err)?;
    if databases.is_empty() && services.is_empty() {
        return Ok(out);
    }
    out.nodes.extend(services.iter().map(attach::service_node));
    let mut prefixes = Vec::new();
    for (spec, network) in &databases {
        let d = ddb::get_database(&spec.slug)
            .await
            .map_err(db_err)?
            .ok_or_else(|| format!("database {} was removed", spec.slug))?;
        if d.status != "active" {
            return Err(JobError::coded(
                "operation.target_busy",
                format_args!("database {} is {}", d.slug, d.status),
            ));
        }
        let server = ddb::get_server_by_id(d.server_id)
            .await
            .map_err(db_err)?
            .ok_or_else(|| format!("database {} has no server", d.slug))?;
        let host = attach::database_address(&i.node, &server, *network)
            .await
            .map_err(db_err)?;
        let host = host.ok_or_else(|| {
            JobError::coded(
                "database.network_unavailable",
                format_args!(
                    "database server {} records no reachable address",
                    server.slug
                ),
            )
        })?;
        out.values
            .extend(attach::database_values(&spec.prefix, &d, &server, host));
        if !prefixes.contains(&spec.prefix) {
            prefixes.push(spec.prefix.clone());
        }
        let port = u16::try_from(server.port).map_err(|e| e.to_string())?;
        out.nodes.push(attach::server_nodes(&server, (host, port)));
        out.targets.push((spec.prefix.clone(), d.id, *network));
        out.summaries.push(json!({
            "instance_id": i.id,
            "slug": d.slug,
            "prefix": spec.prefix,
            "keys": attach::database_keys(&spec.prefix),
            "host": host.to_string(),
            "port": server.port,
            "operation": "attach",
        }));
    }
    let mut env = i.environment.clone();
    env.extend(out.values.clone());
    let access = attach::access(
        &i.node,
        &prefixes,
        &env,
        None,
        &state.domain_suffix,
        &services,
    );
    let environment: Vec<Value> = out
        .values
        .iter()
        .map(|(k, v)| json!({"key": k, "value": render_value(v)}))
        .collect();
    out.order = json!({"environment": environment, "access": access});
    Ok(out)
}

/// One node of an Instance and the access that its container there is about to get.
pub(crate) struct Side<'a> {
    pub node: &'a str,
    pub access: &'a Value,
    /// The nodes behind the endpoints of the databases and services in it.
    pub owners: Vec<EndpointNode>,
    /// Where the container may get, too, though nobody tells ([`paths::Side`]).
    pub untold: Vec<EndpointNode>,
}

/// Opens the way from each of `sides` to every endpoint of its access. An Operation does this before its first order, so a
/// refusal sends none. The paths stay open until it ends, and no node on the way gets strict access while the caller keeps the answer: until
/// the order that gives the access to the containers is answered. One that goes on after a Hub restart had them open before it sent
/// anything: an order that may run already asks nobody again, unless a switch to strict access came since. `nodes` are those where the
/// order makes a way in itself, which no switch comes to in between either.
///
/// # Errors
///
/// As [`paths::open`].
pub(crate) async fn open_paths(
    state: &AppState,
    sides: &[Side<'_>],
    nodes: &[&str],
) -> Result<Option<paths::Admission>, JobError> {
    let reaches = |access: &Value| {
        let endpoints = access["endpoints"].as_array();
        endpoints.is_some_and(|endpoints| !endpoints.is_empty())
    };
    if !sides
        .iter()
        .any(|side| reaches(side.access) || !side.untold.is_empty())
    {
        return match nodes {
            [] => Ok(None),
            _ => paths::admit_again(state, nodes).await.map(Some),
        };
    }
    let mut opened = Vec::new();
    for side in sides {
        let listener = attach::listener_node(side.node, side.access);
        let listener = listener.await.map_err(db_err)?;
        opened.push(paths::Side {
            consumer: side.node,
            access: side.access,
            known: side.owners.iter().cloned().chain(listener).collect(),
            untold: side.untold.clone(),
        });
    }
    let admission = paths::open_sides(state, STEP_PATHS_OPEN, &opened, nodes);
    Ok(Some(Box::pin(admission).await?))
}

/// The default's attachment keys and network access. The agent removes them for the seed and restores them before
/// the units start. Null for an Instance without attachments, which leaves the container's access as it is: one that may still
/// have a websocket listener gets the access of no attachments, which takes that away. Secrets.
async fn deploy_attachments(state: &AppState, i: &Instance) -> Result<Value, JobError> {
    let targets = ddb::targets(i.id).await.map_err(db_err)?;
    let websocket = wdb::target(i.id).await.map_err(db_err)?.is_some();
    let services = nsdb::list(i.id).await.map_err(db_err)?;
    let unsettled = wdb::unsettled(i.id).await.map_err(db_err)?;
    if targets.is_empty() && !websocket && services.is_empty() && !unsettled {
        return Ok(Value::Null);
    }
    let mut keys: Vec<String> = targets
        .iter()
        .flat_map(|t| attach::database_keys(&t.prefix))
        .collect();
    if websocket {
        keys.extend(attach::REVERB_KEYS.map(str::to_owned));
    }
    let environment: Vec<Value> = keys
        .into_iter()
        .filter_map(|key| {
            let value = i.environment.get(&key)?;
            Some(json!({"key": key, "value": render_value(value)}))
        })
        .collect();
    let access = attach::current_access_with_services(i, &state.domain_suffix, &services)
        .await
        .map_err(db_err)?;
    Ok(json!({"environment": environment, "access": access}))
}

/// What `instance.create` sends for the Instance's Conn Server: the node address and port reserved at admission, the
/// server's label `<instance>.<project slug>` and the workspace project's title.
async fn conn_params(i: &Instance, p: &Project, domain: Option<&str>) -> Result<Value, JobError> {
    let env = crate::db::conn::get(i.id)
        .await
        .map_err(db_err)?
        .ok_or_else(|| {
            JobError::coded(
                "instance.conn_missing",
                "the Instance has no Conn Server port",
            )
        })?;
    let node = crate::db::get_node(&i.node)
        .await
        .map_err(db_err)?
        .ok_or_else(|| format!("node {} was removed", i.node))?;
    let host = crate::api::instances::conn_address(&node)
        .map_err(|e| e.message)?
        .to_string();
    // A failed create on an older Hub may have reserved the relay address.
    // Keep the port and repair the stored URL before retrying the order.
    if node.platform == "linux" && env.url != format!("http://{host}:{}", env.port) {
        crate::db::conn::relocate(i.id, &i.node, &host, env.port, Utc::now())
            .await
            .map_err(db_err)?;
    }
    Ok(publication_payload(i, p, &host, &i.node, env.port, domain))
}

/// Where a transfer's destination publishes the Instance's Conn Server: its address and the port reserved there.
pub async fn conn_publication(i: &Instance, node: &str, port: u16) -> Result<Value, JobError> {
    let p = project_by_id(i.project_id).await?;
    let host = conn_host(node).await?;
    Ok(publication_payload(
        i,
        &p,
        &host,
        node,
        port,
        instance_domain(i).await?.as_deref(),
    ))
}

pub(super) async fn conn_host(node: &str) -> Result<String, String> {
    let node = crate::db::get_node(node)
        .await
        .map_err(db_err)?
        .ok_or_else(|| format!("node {node} was removed"))?;
    crate::api::instances::conn_address(&node)
        .map(|ip| ip.to_string())
        .map_err(|e| e.message)
}

/// The `conn` order: where the proxy listens, the server's label and title, and the Instance's Orbit identity, which
/// the agent writes to the container's `/etc/orbit/instance` for Conn Server's `orbitInstance`. `node` is the node
/// that serves the Instance (a transfer's destination) and `domain` its primary Route domain, if any. No secrets.
fn publication_payload(
    i: &Instance,
    p: &Project,
    host: &str,
    node: &str,
    port: u16,
    domain: Option<&str>,
) -> Value {
    json!({
        "listen": host,
        "port": port,
        "label": format!("{}.{}", i.name, p.slug),
        "title": p.name,
        "project_id": p.id,
        "instance_id": i.id,
        "project_slug": p.slug,
        "instance_name": i.name,
        "node_name": node,
        "url": domain.map(|d| format!("https://{d}")),
    })
}

async fn conn_url(id: i64) -> Result<Option<String>, String> {
    Ok(crate::db::conn::get(id)
        .await
        .map_err(db_err)?
        .map(|c| c.url))
}

const DEFAULT_AUTOMATIC_ORIGIN: &str = "auto";

/// The Operation input identifies automatic development deploys as `auto`.
pub(super) fn automatic_deploy_origin(i: &Instance) -> &'static str {
    if i.has_own_seed() {
        DEFAULT_AUTOMATIC_ORIGIN
    } else {
        crate::db::deployments::origin::AUTOMATIC
    }
}

/// Records an admitted deploy. Production deploys can be superseded until their runner claims them.
pub(crate) async fn record_deploy(
    i: &Instance,
    commit: Option<&str>,
    origin: &str,
) -> crate::db::Result<crate::db::Operation> {
    let mut input = json!({"instance_id": i.id, "commit": commit, "origin": origin});
    if let Some(worker) = &i.worker_node {
        input["worker_node"] = json!(worker);
    }
    if i.is_production() {
        super::record_queued_deploy(&i.node, input).await
    } else {
        super::record(&i.node, DEPLOY, input).await
    }
}

/// Records a default's manual deploy `queued` behind the copies that hold its seed. It holds the default at once; the
/// automatic deployment worker claims it ([`super::auto_deploy::start_seed_waiting_deploy`]) once no copy holds the seed.
pub(crate) async fn record_seed_waiting_deploy(
    i: &Instance,
    commit: Option<&str>,
    origin: &str,
) -> crate::db::Result<crate::db::Operation> {
    debug_assert!(i.has_own_seed());
    let mut input =
        json!({"instance_id": i.id, "commit": commit, "origin": origin, WAITS_FOR_SEED: true});
    if let Some(worker) = &i.worker_node {
        input["worker_node"] = json!(worker);
    }
    super::record_queued_deploy(&i.node, input).await
}

/// Runs the production release or the default's whole deploy action and records deployment history.
pub async fn deploy(state: AppState, id: i64, commit: Option<String>, origin: String) -> JobResult {
    let (i, p) = load(id).await?;
    let run = super::deployments::Run {
        instance_id: i.id,
        node: &i.node,
        kind: crate::db::deployments::kind::DEPLOY,
        origin: if origin == DEFAULT_AUTOMATIC_ORIGIN {
            crate::db::deployments::origin::AUTOMATIC
        } else {
            &origin
        },
        branch: i.deployment_branch(),
        commit: commit.as_deref(),
        from_commit: i.deployed_commit(),
    };
    let job = async {
        if i.is_production() {
            super::production::deploy(&state, &i, &p, commit.clone()).await
        } else {
            deploy_default(&state, &i, &p, commit.clone(), &origin).await
        }
    };
    super::deployments::tracked(run, job).await
}

pub use orbit_hub_core::operations::kinds::instances::*;
pub use orbit_hub_core::validation::instance::*;

/// The sides whose paths are open ([`open_paths`]).
const STEP_PATHS_OPEN: &str = "paths.open";

const STEP_DEPLOY_WOKE: &str = "deploy.woke";
const STEP_DEPLOY_COMMITTED: &str = "deploy.committed";
const STEP_DEPLOY_SLEEP: &str = "deploy.sleep";

async fn deploy_default(
    state: &AppState,
    i: &Instance,
    p: &Project,
    commit: Option<String>,
    origin: &str,
) -> JobResult {
    let mut work = Work::start();
    let id = i.id;
    let (i, p) = (i.clone(), p.clone());
    let committed = match load_step(STEP_DEPLOY_COMMITTED).await? {
        Some(saved) => {
            work.resume(&saved);
            saved
        }
        None => {
            require_online(state, &i.node).await?;
            // The deploy steps can use what the default attaches.
            let attachments = deploy_attachments(state, &i).await?;
            let access = attachments["access"].clone();
            let side = Side {
                node: &i.node,
                access: &access,
                owners: attach::endpoint_nodes(&i, &i.node).await.map_err(db_err)?,
                untold: Vec::new(),
            };
            let _admission = open_paths(state, &[side], &[]).await?;
            let woke_step = load_step(STEP_DEPLOY_WOKE).await?;
            let was_asleep = i.power == idb::power::ASLEEP || woke_step.is_some();
            let (wake_supports_auto_sleep, wake) = if let Some(saved) = &woke_step {
                work.resume(saved);
                (
                    saved["automatic_sleep"].as_bool() == Some(true),
                    saved["phase"].clone(),
                )
            } else {
                let t = Instant::now();
                let supported = super::power::ensure_awake(state, &i, Some("deploy-wake")).await?;
                let mut wake = Value::Null;
                if was_asleep {
                    wake = timings::entry(PhaseState::Done, t.elapsed());
                    record_step(
                        STEP_DEPLOY_WOKE,
                        &json!({
                            "woke": true,
                            "automatic_sleep": supported,
                            "phase": wake,
                            "elapsed_ms": work.ms(),
                        }),
                    )
                    .await?;
                }
                (supported, wake)
            };
            let run_deploy = async {
                let branch = i.branch.clone().ok_or_else(|| {
                    JobError::coded("instance.default_missing", "the default has no branch yet")
                })?;
                // As Orbit's deploy-default: the Project's dev deploy steps, not its setup steps.
                let steps = crate::db::steps::dev_deploy_steps(p.id)
                    .await
                    .map_err(db_err)?;
                let preserve_step_records: Vec<String> = idb::setup_steps(p.id)
                    .await
                    .map_err(db_err)?
                    .into_iter()
                    .map(|s| s.name)
                    .collect();
                let source_token =
                    crate::github::source_token(&state.github_api, &p, crate::github::Access::Read)
                        .await?
                        .map(|t| t.token);
                // A changed PHP or Bun minor takes effect with the deploy, once the node serves it.
                let runtime = runtime_selection(&i).await?;
                let order = crate::operations::next_order_id(action::INSTANCE_DEPLOY);
                crate::operations::ensure_runtimes(state, &[&i.node], (&i.node, &order)).await?;
                let plan =
                    jobs::plan_instance_processes(&process_target(&i, &p, false).await?).await?;
                let boot_autostart = if i.has_own_seed() {
                    Some(if i.never_sleep { "default" } else { "disable" })
                } else {
                    None
                };
                let params = json!({
                    "runtime": runtime,
                    "instance_id": i.id,
                    "instance_name": i.name,
                    "address": i.address,
                    "boot_autostart": boot_autostart,
                    "repository_url": p.repository_url,
                    "source_token": source_token,
                    "branch": branch,
                    "commit": commit,
                    "origin": origin,
                    "application": application(&i, &p),
                    "php_index": php_index_policy(&i, &p),
                    "steps": steps,
                    "preserve_step_records": preserve_step_records,
                    "web": web(&i, &p),
                    "processes": jobs::instance_params(&plan.records),
                    "attachments": attachments,
                    "nested": nested_fleet(&i, &p).await?,
                });
                // The container takes the attachments before the steps, which may fail.
                let web = crate::db::websockets::Side::Web;
                if !access.is_null() {
                    attach::doubt_listener(i.id, web, &i.node, &access)
                        .await
                        .map_err(db_err)?;
                }
                let answer = async {
                    let out = send_action(state, &i.node, action::INSTANCE_DEPLOY, params).await?;
                    if i.is_arm_default() && out["commit"].as_str() != commit.as_deref() {
                        return Err(JobError::coded(
                            "instance.default_seed_missing",
                            "Native deploy returned another commit",
                        ));
                    }
                    let commit = out["commit"]
                        .as_str()
                        .ok_or("deploy: the answer has no commit")?
                        .to_owned();
                    let seed = out["seed"]["snapshot"]
                        .as_str()
                        .or(out["seed"].as_str())
                        .ok_or("deploy: the answer has no seed")?
                        .to_owned();
                    Ok::<_, JobError>((out, commit, seed))
                };
                let (out, commit, seed) = match answer.await {
                    Ok(answer) => answer,
                    Err(e) => {
                        jobs::abandon_instance_plan(&plan).await?;
                        return Err(e);
                    }
                };
                let deployed = out["deployed"].as_bool() == Some(true);
                let woke_for_deploy = was_asleep || out["woke"].as_bool() == Some(true);
                let mut phases = out["phases"].clone();
                add_phase(&mut phases, "wake", &wake);
                // Whether or not the default moved, the agent converged its Processes to the plan.
                let now = Utc::now();
                let saved = crate::db::transaction(async |_| {
                    // A new revision tells every replica to fetch the seed again. A no-op that left the
                    // stored seed in place must not start a transfer of a snapshot the replicas hold.
                    let stored = idb::get(id).await?;
                    let seed_changed = deployed
                        || out["phases"]["seed"]["state"] == "done"
                        || stored.as_ref().is_none_or(|s| {
                            s.seed_snapshot.as_deref() != Some(seed.as_str())
                                || s.seed_commit.as_deref() != Some(commit.as_str())
                        });
                    if seed_changed {
                        idb::set_seed(id, &seed, &commit, now).await?;
                    }
                    if !access.is_null() {
                        attach::bind_listener(i.id, web, &i.node, &access).await?;
                    }
                    let removed =
                        jobs::record_result(&plan, jobs::Outcome::Installed(&out["started"]))
                            .await?;
                    let result = with_fleet(
                        json!({
                            "instance_id": i.id,
                            "deployed": deployed,
                            "commit": commit,
                            "seed": seed,
                            "steps": out["steps"],
                            "best_effort_steps": best_effort_steps(&out["steps"]),
                            "cleaned": out["cleaned"],
                            "processes_removed": removed,
                            "phases": phases,
                        }),
                        &out["fleet"],
                    );
                    let saved = json!({
                        "was_asleep": woke_for_deploy,
                        "automatic_sleep": out["automatic_sleep"].as_bool() == Some(true),
                        "elapsed_ms": work.ms(),
                        "result": result,
                    });
                    if let Some(op) = super::current_operation() {
                        crate::db::put_operation_step(op, STEP_DEPLOY_COMMITTED, &saved, now)
                            .await?;
                    }
                    Ok(saved)
                })
                .await
                .map_err(db_err)?;
                Ok::<_, JobError>(saved)
            };
            match run_deploy.await {
                Ok(saved) => saved,
                Err(e) => {
                    // Best-effort return to sleep on failed refresh ONLY when this agent positively
                    // confirmed `automatic_sleep: true` on `deploy-wake`, without masking the deploy
                    // failure or touching the previous usable seed.
                    if wake_supports_auto_sleep
                        && let Err(sleep_err) = super::power::auto_sleep_default(
                            state,
                            id,
                            "deploy-fail-sleep",
                            !was_asleep,
                        )
                        .await
                    {
                        tracing::warn!(
                            instance_id = id,
                            %sleep_err,
                            "automatic default sleep after failed deploy errored"
                        );
                    }
                    return Err(e);
                }
            }
        }
    };
    let woke_for_deploy = committed["was_asleep"].as_bool().unwrap_or(false);
    let supports_auto_sleep = committed["automatic_sleep"].as_bool() == Some(true);
    let mut result = committed["result"].clone();
    timings::complete(&mut result["phases"]);
    if supports_auto_sleep {
        let sleep = auto_sleep_step(
            state,
            id,
            STEP_DEPLOY_SLEEP,
            "deploy-sleep",
            !woke_for_deploy,
            &mut work,
        )
        .await?;
        add_sleep(&mut result, &sleep);
    }
    result["seconds"] = json!(work.seconds(&result["phases"]));
    Ok(result)
}

/// The work a create or deploy did: this run's, and what the checkpoints it resumed from recorded of earlier runs. The
/// time a Hub was down does not count.
struct Work {
    before_ms: u64,
    since: Instant,
}

impl Work {
    fn start() -> Self {
        Self {
            before_ms: 0,
            since: Instant::now(),
        }
    }

    /// Adds the work up to the checkpoint `saved`; a row from before `elapsed_ms` adds nothing.
    fn resume(&mut self, saved: &Value) {
        self.add(saved["elapsed_ms"].as_u64().unwrap_or_default());
    }

    fn add(&mut self, ms: u64) {
        self.before_ms = self.before_ms.saturating_add(ms);
    }

    fn ms(&self) -> u64 {
        self.before_ms
            .saturating_add(timings::millis(self.since.elapsed()))
    }

    /// The seconds of a result with `phases`. They run one after another, so their total is the least the work took: a
    /// Hub that restarted while the agent worked measured only the end of that order.
    fn seconds(&self, phases: &Value) -> f64 {
        timings::seconds(self.ms().max(timings::total_ms(phases)))
    }
}

/// Adds the Hub's own phase to an agent's `phases`, which an older agent does not answer. A null `entry`, from a step row
/// that kept none, adds nothing.
fn add_phase(phases: &mut Value, name: &str, entry: &Value) {
    if entry.is_null() {
        return;
    }
    if !phases.is_object() {
        *phases = json!({});
    }
    phases[name] = entry.clone();
}

/// The entry of the create phase behind `step`, kept beside it: a `resumed` create that found the step done reports what
/// the phase took, not its lookup.
async fn phase_step(
    step: &str,
    resumed: bool,
    elapsed: Duration,
    work: &mut Work,
) -> Result<Value, String> {
    let step = format!("{step}.phase");
    if resumed && let Some(saved) = load_step(&step).await? {
        work.add(timings::entry_ms(&saved));
        return Ok(saved);
    }
    let entry = timings::entry(PhaseState::Done, elapsed);
    record_step(&step, &entry).await?;
    Ok(entry)
}

/// The automatic sleep that ends a default's create or deploy, once per Operation. `step` keeps its outcome with its
/// phase's entry; null when the Instance does not sleep by itself.
async fn auto_sleep_step(
    state: &AppState,
    id: i64,
    step: &str,
    order: &str,
    respect_recent_activity: bool,
    work: &mut Work,
) -> Result<Value, String> {
    if let Some(saved) = load_step(step).await? {
        work.add(timings::entry_ms(&saved["phase"]));
        return Ok(saved);
    }
    let t = Instant::now();
    let slept = super::power::auto_sleep_default(state, id, order, respect_recent_activity).await?;
    let outcome = slept.map_or(Value::Null, |mut outcome| {
        let state = if outcome["sleep"]["skipped"] == true {
            PhaseState::Skipped
        } else if outcome["sleep"]["error"].is_null() {
            PhaseState::Done
        } else {
            PhaseState::Failed
        };
        outcome["phase"] = timings::entry(state, t.elapsed());
        outcome
    });
    record_step(step, &outcome).await?;
    Ok(outcome)
}

/// Adds an [`auto_sleep_step`]'s outcome to the result.
fn add_sleep(result: &mut Value, sleep: &Value) {
    if sleep.is_object() {
        result["power"] = sleep["power"].clone();
        result["sleep"] = sleep["sleep"].clone();
        add_phase(&mut result["phases"], "sleep", &sleep["phase"]);
    }
}

/// instance.destroy: the node deletes the container and the mirror, then the record goes. On failure the Instance is
/// `failed`.
pub async fn destroy(state: AppState, id: i64) -> JobResult {
    let started = Instant::now();
    let phases = Phases::default();
    let res = async {
        let (i, p) = phases.run_async("load", load(id)).await?;
        phases.run_async("online", require_online(&state, &i.node)).await?;
        if let Some(worker_node) = i.worker_node.as_deref() {
            phases.run_async("worker_online", require_online(&state, worker_node)).await?;
        }
        // The Routes go first, so Caddy never proxies to a container that is gone and nothing writes to the application
        // while the teardown steps run (Orbit's order). The attachments go with the record: the container and its `.env`
        // go too.
        phases.run_async("routes", withdraw_routes(&state, id, true, &phases)).await?;
        let params = if i.is_production() {
            json!({"instance_id": i.id, "flavor": "production"})
        } else {
            let teardown = phases.run_async("steps", crate::db::steps::teardown_steps(p.id))
                .await
                .map_err(db_err)?;
            let nested = phases.run_async("membership", crate::db::nested_fleets::instance(i.id))
                .await
                .map_err(db_err)?
                .is_some();
            // A nested Instance's container is stopped through its inner guests before its volume comes off, so a
            // frozen one is woken first, as one with teardown steps is.
            if (!teardown.is_empty() || nested) && i.power == idb::power::ASLEEP {
                let wake = super::power::ensure_awake(&state, &i, Some("destroy-wake"));
                match phases.run_async("wake", wake).await {
                    Ok(_) => {}
                    // A failed Instance's container may already be gone; let destroy finish cleaning up.
                    Err(e) if e.message().contains("unknown_target") => {}
                    Err(e) => return Err(e),
                }
            }
            let fleet = if nested {
                phases.run_async("fleet", crate::db::nested_fleets::get(p.id))
                    .await
                    .map_err(db_err)?
            } else {
                None
            };
            json!({"instance_id": i.id, "application": application(&i, &p), "teardown_steps": teardown, "nested": nested, "fleet": fleet})
        };
        let out = if let Some(worker_node) = i.worker_node.as_deref() {
            let web = send_step(
                &state,
                &i.node,
                action::INSTANCE_DESTROY,
                "destroy-web",
                params.clone(),
            );
            let mut web_out = phases.run_async("web", web).await?;
            let worker = send_step(
                &state,
                worker_node,
                action::INSTANCE_DESTROY,
                "destroy-worker",
                params,
            );
            let mut worker_out = phases.run_async("worker", worker).await?;
            if let Some(phases) = worker_out.get_mut("phases") {
                timings::complete(phases);
            }
            if let Some(obj) = web_out.as_object_mut() {
                obj.insert("worker".into(), worker_out);
            }
            web_out
        } else {
            let send = send_action(&state, &i.node, action::INSTANCE_DESTROY, params);
            phases.run_async("agent", send).await?
        };
        // The agent's own phases are parts of `agent` (or `web`). A split worker's stay in `worker`.
        phases.merge(&out["phases"]);
        for extension in crate::extensions::registry().iter() {
            let teardown = extension.teardown_instance(id);
            let phase = format!("extension:{}", extension.slug());
            phases.run_async(&phase, teardown).await.map_err(|error| {
                JobError::from_parts(error.message, Some(error.code.to_owned()), None)
            })?;
        }
        Ok(out)
    }
    .await;
    match res {
        Ok(mut out) => {
            // The Instance's leases and database ownership go with it, in the same transaction.
            let records = crate::db::transaction(async |_| {
                ddb::forget_instance(id, Utc::now()).await?;
                // Even a non-task Instance can release the last Conn port needed by a VM.
                if let Some(copy) = idb::get(id).await?
                    && crate::db::get_node(&copy.node)
                        .await?
                        .is_some_and(|node| node.platform == "macos")
                {
                    crate::extensions::vm_capacity_raised(&copy.node).await?;
                }
                idb::delete(id).await
            });
            let forgotten = phases.run_async("records", records).await;
            if let Err(error) = forgotten {
                log_failed_destroy(id, "database", &phases);
                return Err(db_err(error).into());
            }
            if let Some(result) = out.as_object_mut() {
                result.insert("phases".into(), phases.to_value());
                result.insert("seconds".into(), json!(secs(started)));
            }
            Ok(out)
        }
        Err(e) => {
            let failed = phases
                .run_async("failed", idb::set_status(id, status::FAILED, Utc::now()))
                .await;
            log_failed_destroy(id, e.code(), &phases);
            failed.map_err(db_err)?;
            crate::extensions::instance_removal_changed(id).await;
            Err(e)
        }
    }
}

/// A failed destroy has no result to keep its phases. Only the error's code: its text can hold a command's output.
fn log_failed_destroy(instance_id: i64, code: &str, phases: &Phases) {
    tracing::info!(instance_id, code, phases = %phases.to_value(), "instance.destroy failed");
}

/// A nested Instance's result carries the agent's `fleet` answer: what its inner fleet was brought onto and how (the
/// runtime kept or published, each binary's source, the agents switched, the converge). A plain Instance has none.
fn with_fleet(mut result: Value, fleet: &Value) -> Value {
    if !fleet.is_null() {
        result["fleet"] = fleet.clone();
    }
    result
}

/// The exit code of each dev deploy step that is not required and ran, by name (Orbit's `best_effort_steps`).
fn best_effort_steps(steps: &Value) -> Value {
    let codes: Map<String, Value> = steps
        .as_array()
        .into_iter()
        .flatten()
        .filter(|s| s.get("exit_code").is_some())
        .filter_map(|s| Some((s["name"].as_str()?.to_owned(), s["exit_code"].clone())))
        .collect();
    Value::Object(codes)
}

pub(super) fn secs(t: Instant) -> f64 {
    timings::seconds(timings::millis(t.elapsed()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::projects as pdb;
    use crate::db::{self, Operation};

    fn project(root: Option<&str>, kind: &str) -> Project {
        Project {
            id: 1,
            name: "shop".into(),
            slug: "shop".into(),
            code: "SHO".into(),
            kind: kind.into(),
            repository_url: Some("https://github.com/a/shop".into()),
            repository_identity: None,
            source_access: "github_app".into(),
            default_branch: Some("main".into()),
            root: root.map(str::to_owned),
            node: None,
            instructions: None,
            mail: orbit_proto::DevelopmentMail::default(),
            php_version: Some("8.5".into()),
            bun_version: None,
            icon: None,
            icon_revision: 0,
            external_domains: Vec::new(),
            egress_allow_domains: Vec::new(),
            app_bundle_ids: Vec::new(),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    #[test]
    fn a_linux_create_branches_a_missing_branch_from_the_default_branch() {
        let mut p = project(None, "laravel-app");
        assert_eq!(linux_base_branch(&p), Some("main"));
        // Unset, empty or no branch name: the create leaves `base_branch` out and the node keeps its old fallback.
        for unusable in [
            None,
            Some(""),
            Some("-main"),
            Some("a..b"),
            Some("refs/../x"),
        ] {
            p.default_branch = unusable.map(str::to_owned);
            assert_eq!(linux_base_branch(&p), None, "{unusable:?}");
        }
    }

    fn gated_default(commit: &str) -> Instance {
        let mut d = instance(None);
        d.branch = Some("main".into());
        d.auto_deploy.enabled = true;
        d.auto_deploy.merge_check = Some("Required checks".into());
        d.seed_commit = Some(commit.into());
        d.seed_snapshot = Some(format!("seed-{commit}"));
        d
    }

    /// A new branch of a feature copy, or of a task copy without a nested fleet, starts at the seed, never past the
    /// default's merge check. A nested task copy starts at the default branch.
    #[test]
    fn copies_of_the_gated_default_start_at_its_seed_except_nested_tasks() {
        let mut p = project(None, "monorepo");
        let d = gated_default(&"ab12".repeat(10));
        assert_eq!(linux_copy_base_branch(&p, &d, true), Some("main"));
        p.default_branch = None;
        assert_eq!(linux_copy_base_branch(&p, &d, true), None);
        p.default_branch = Some("main".into());
        let base = |d: &Instance| linux_copy_base_branch(&p, d, false);
        assert_eq!(base(&d), None);

        for gate in [None, Some(""), Some(" ")] {
            let mut other = d.clone();
            other.auto_deploy.merge_check = gate.map(str::to_owned);
            assert_eq!(base(&other), Some("main"));
        }
        let mut other = d.clone();
        other.auto_deploy.enabled = false;
        assert_eq!(base(&other), Some("main"));
        let mut other = d.clone();
        other.branch = Some("release".into());
        assert_eq!(base(&other), Some("main"));
        let mut other = d.clone();
        other.name = "default-3".into();
        assert_eq!(base(&other), Some("main"));
        let mut other = d;
        other.project_id += 1;
        assert_eq!(base(&other), Some("main"));
    }

    #[test]
    fn a_task_needs_a_full_lowercase_commit_and_its_matching_seed() {
        let p = project(None, "monorepo");
        let base = |d: &Instance| linux_copy_base_branch(&p, d, false);
        assert_eq!(base(&gated_default(&"a".repeat(64))), None);
        for bad in [
            "a".repeat(39),
            "b".repeat(41),
            "G".repeat(40),
            "A".repeat(64),
            "z".repeat(64),
        ] {
            assert_eq!(base(&gated_default(&bad)), Some("main"), "{bad}");
        }
        let mut d = gated_default(&"a".repeat(40));
        d.seed_snapshot = Some(format!("seed-{}", "b".repeat(40)));
        assert_eq!(base(&d), Some("main"));
        d.seed_snapshot = None;
        assert_eq!(base(&d), Some("main"));
        let mut d = gated_default(&"a".repeat(40));
        d.seed_commit = None;
        assert_eq!(base(&d), Some("main"));
    }

    /// The `conn` order names the Instance's Orbit identity for `/etc/orbit/instance`, and the serving node.
    #[test]
    fn the_conn_publication_names_the_orbit_identity_of_the_instance() {
        let mut p = project(None, "laravel-app");
        p.id = 12;
        p.name = "Shop \"$HOME\"".into();
        let mut i = instance(None);
        i.id = 345;
        i.name = "feature-x".into();
        let v = publication_payload(&i, &p, "10.0.0.7", "shark", 41000, Some("x.shop.orbit"));
        assert_eq!(
            v,
            json!({
                "listen": "10.0.0.7",
                "port": 41000,
                "label": "feature-x.shop",
                "title": "Shop \"$HOME\"",
                "project_id": 12,
                "instance_id": 345,
                "project_slug": "shop",
                "instance_name": "feature-x",
                "node_name": "shark",
                "url": "https://x.shop.orbit",
            })
        );
        // A transfer names its destination node; an Instance without a Route has no URL.
        let moved = publication_payload(&i, &p, "10.0.0.8", "beast", 41001, None);
        assert_eq!(moved["node_name"], "beast");
        assert_eq!(moved["listen"], "10.0.0.8");
        assert!(moved["url"].is_null());
    }

    fn instance(root: Option<&str>) -> Instance {
        Instance {
            id: 3,
            project_id: 1,
            node: "n".into(),
            worker_node: None,
            name: "default".into(),
            branch: None,
            root: root.map(str::to_owned),
            domain: None,
            status: status::CREATING.into(),
            container: None,
            address: None,
            starting_commit: None,
            source_instance_id: None,
            seed_snapshot: None,
            seed_commit: None,
            environment: Map::new(),
            created_at: Utc::now(),
            updated_at: Utc::now(),
            kind: "development".into(),
            candidate_instance_id: None,
            release_live: None,
            release_old: None,
            release_artifact: None,
            deployment_branch: None,
            shared_paths: None,
            auto_deploy: idb::AutoDeploy::default(),
            power: idb::power::AWAKE.into(),
            never_sleep: false,
            metrics: false,
            php_version: None,
            bun_version: None,
            ip: None,
            remote_control: None,
        }
    }

    #[test]
    fn only_development_defaults_of_php_capable_projects_request_an_index() {
        let mut i = instance(None);
        for (kind, policy) in [
            ("laravel-app", "php"),
            ("laravel-package", "php"),
            ("symfony-app", "php"),
            ("monorepo", "composer"),
            ("node-package", "skip"),
            ("generic", "skip"),
        ] {
            assert_eq!(php_index_policy(&i, &project(None, kind)), policy, "{kind}");
        }
        let laravel = project(None, "laravel-app");
        i.name = "feature".into();
        assert_eq!(php_index_policy(&i, &laravel), "skip");
        i.name = "default".into();
        i.kind = idb::kind::PRODUCTION.into();
        assert_eq!(php_index_policy(&i, &laravel), "skip");
    }

    #[test]
    fn application_folder_drops_the_public_segment() {
        let p = project(Some("public"), "laravel-app");
        assert_eq!(application(&instance(None), &p), "/srv/workspace");
        assert_eq!(
            web_root(&instance(None), &p).as_deref(),
            Some("/srv/workspace/public")
        );
        let p = project(Some("apps/web/public"), "monorepo");
        assert_eq!(application(&instance(None), &p), "/srv/workspace/apps/web");
        assert_eq!(
            application(&instance(Some("site")), &p),
            "/srv/workspace/site"
        );
        assert_eq!(web(&instance(None), &p)["serve"], "php");
        // A static panel's `.env` and sources stay outside its served `dist/`.
        let p = project(Some("conn/apps/gpui/panels/pull-request/dist"), "monorepo");
        // Every plan that carries `web` (create, deploy, transfer import) serves it statically.
        assert_eq!(
            web(&instance(None), &p),
            json!({
                "root": "/srv/workspace/conn/apps/gpui/panels/pull-request/dist",
                "application": "/srv/workspace/conn/apps/gpui/panels/pull-request",
                "serve": "static",
            })
        );
        assert_eq!(
            application(&instance(None), &p),
            "/srv/workspace/conn/apps/gpui/panels/pull-request"
        );
        assert_eq!(
            web_root(&instance(None), &p).as_deref(),
            Some("/srv/workspace/conn/apps/gpui/panels/pull-request/dist")
        );
        let p = project(Some("."), "laravel-package");
        assert_eq!(application(&instance(None), &p), "/srv/workspace");
        assert_eq!(web_root(&instance(None), &p), None);
        assert!(!serves_web(&p));
    }

    #[test]
    fn env_values_render_as_literal_dotenv_values() {
        // These encodings round-trip through Dotenv::parse with APP_KEY already defined.
        for (value, encoded) in [
            ("pw${APP_KEY}x", r#""pw\${APP_KEY}x""#),
            ("$1", r#""\$1""#),
            ("a\tb", "\"a\tb\""),
            ("a\u{b}b", "\"a\u{b}b\""),
            ("a\u{c}b", "\"a\u{c}b\""),
            (r#"a#"'\"#, r#""a#\"'\\""#),
            (r"\${APP_KEY}", r#""\\\${APP_KEY}""#),
        ] {
            assert_eq!(render_value(&json!(value)), encoded, "input {value:?}");
        }
    }

    #[test]
    fn env_render_quotes_and_merge_names_own_every_key() {
        let values = Map::from_iter([
            ("APP_NAME".to_owned(), json!("My Shop")),
            ("APP_KEY".to_owned(), json!("base64:abc=")),
            ("Q".to_owned(), json!("a\"b")),
        ]);
        assert_eq!(
            render_env(&values),
            "APP_KEY=base64:abc=\nAPP_NAME=\"My Shop\"\nQ=\"a\\\"b\"\n"
        );
        let mut i = instance(None);
        i.environment = values;
        i.domain = Some("feature.shop.orbit".into());
        let source = SeedSource {
            domain: Some("shop.orbit".into()),
            ..Default::default()
        };
        let names = merge_names(&i, Some(&source));
        assert_eq!(names["own"], json!(["APP_KEY", "APP_NAME", "Q"]));
        assert_eq!(names["drop"], json!([]));
        assert_eq!(
            names["hosts"],
            json!({"from": ["shop.orbit"], "to": "feature.shop.orbit"})
        );
        assert_eq!(merge_names(&i, None)["hosts"]["from"], json!([]));
    }

    // Ported from Orbit's `seed_merge` rules: the default's attachment keys are dropped and its credentials guarded.
    #[test]
    fn a_copy_drops_and_guards_its_defaults_attachment_keys() {
        let source = SeedSource {
            domain: None,
            attachments: vec![
                SourceAttachment {
                    prefix: "DB".into(),
                    driver: "pgsql".into(),
                },
                SourceAttachment {
                    prefix: "REPORTING".into(),
                    driver: "mysql".into(),
                },
            ],
            websocket: true,
        };
        let (drop, guard) = source.drop_and_guard();
        for key in [
            "DB_CONNECTION",
            "DB_HOST",
            "DB_PORT",
            "DB_DATABASE",
            "DB_USERNAME",
            "DB_PASSWORD",
            "DB_URL",
            "REPORTING_HOST",
            "BROADCAST_CONNECTION",
            "REVERB_APP_SECRET",
            "REVERB_HOST",
        ] {
            assert!(drop.contains(key), "{key}");
        }
        assert_eq!(drop.len(), 7 + 7 + 7);
        assert_eq!(
            guard.into_iter().collect::<Vec<_>>(),
            [
                "DB_DATABASE",
                "DB_PASSWORD",
                "DB_USERNAME",
                "REPORTING_DATABASE",
                "REPORTING_PASSWORD",
                "REPORTING_USERNAME",
                "REVERB_APP_SECRET"
            ]
        );
    }

    #[laravel::test(app = crate::app::testing)]
    async fn valkey_attachment_drops_database_key_without_guarding_it(app: laravel::Application) {
        let _s = crate::api::tests::state(&app).await;
        let now = Utc::now();
        db::insert_node("n1", "h", &[], now).await.unwrap();
        let pid = orbit_hub_test_support::project("shop").await;
        let default = idb::insert(
            &idb::NewInstance {
                project_id: pid,
                node: "n1".into(),
                worker_node: None,
                name: "default".into(),
                branch: Some("main".into()),
                root: None,
                domain: Some("shop.orbit".into()),
                source_instance_id: None,
                environment: Map::new(),
            },
            now,
        )
        .await
        .unwrap();
        let pg_server = ddb::upsert_server("pg", "pgsql", "n1", "18", 5432, now)
            .await
            .unwrap()
            .unwrap();
        let vk_server = ddb::upsert_server("vk", "redis", "n1", "8.1", 6379, now)
            .await
            .unwrap()
            .unwrap();
        let pg = ddb::insert_database(
            &ddb::NewDatabase {
                slug: "shop-pg",
                driver: "pgsql",
                server_id: pg_server,
                database: "shop_pg",
                locale: None,
                username: "shop_pg_user",
                password: "pg-secret-password",
                acl_rules: None,
            },
            now,
        )
        .await
        .unwrap()
        .unwrap();
        let vk = ddb::insert_database(
            &ddb::NewDatabase {
                slug: "shop-vk",
                driver: "redis",
                server_id: vk_server,
                database: "0",
                locale: None,
                username: "shop_vk_user",
                password: "vk-secret-password",
                acl_rules: Some("on ~shop:* +@all"),
            },
            now,
        )
        .await
        .unwrap()
        .unwrap();
        for id in [pg, vk] {
            ddb::set_database_status(id, "active", now).await.unwrap();
        }
        ddb::set_target(default.id, "DB", pg, now).await.unwrap();
        ddb::set_target(default.id, "REDIS", vk, now).await.unwrap();

        let source = SeedSource::read(&default).await.unwrap();
        let (drop, guard) = source.drop_and_guard();
        assert!(drop.contains("REDIS_DATABASE"));
        assert!(drop.contains("REDIS_HOST"));
        assert!(drop.contains("REDIS_PORT"));
        assert!(drop.contains("DB_DATABASE"));
        assert_eq!(
            guard.into_iter().collect::<Vec<_>>(),
            [
                "DB_DATABASE",
                "DB_PASSWORD",
                "DB_USERNAME",
                "REDIS_PASSWORD",
                "REDIS_USERNAME",
            ]
        );
    }

    #[test]
    fn best_effort_steps_name_each_exit_code() {
        let steps = json!([
            {"name": "composer", "state": "done", "seconds": 1.0},
            {"name": "warm", "state": "done", "seconds": 0.2, "exit_code": 3},
            {"name": "cache", "state": "skipped"},
        ]);
        assert_eq!(best_effort_steps(&steps), json!({"warm": 3}));
        assert_eq!(best_effort_steps(&Value::Null), json!({}));
    }

    #[test]
    fn a_nested_result_carries_the_fleet_answer_and_a_plain_one_does_not() {
        let fleet = json!({"runtime": {"kept": "unchanged"}, "converged": false,
            "timings": {"start_ms": 12, "proof_rounds": 1}});
        assert_eq!(with_fleet(json!({"commit": "c"}), &fleet)["fleet"], fleet);
        assert!(
            with_fleet(json!({"commit": "c"}), &Value::Null)
                .get("fleet")
                .is_none()
        );
    }

    /// Without attachments a deploy leaves the container's access alone, unless a first attachment that failed may have left a
    /// listener there: then it carries the access of none, which takes that away and settles it.
    #[laravel::test(app = crate::app::testing)]
    async fn a_deploy_takes_away_what_a_failed_first_attachment_left(app: laravel::Application) {
        use crate::db::websockets::{self as wdb, Binding, Side};

        let s = crate::api::tests::state(&app).await;
        let now = Utc::now();
        for node in ["dev", "reverb"] {
            db::insert_node(node, "h", &[], now).await.unwrap();
        }
        let id =
            crate::api::instances::tests::instance_on("dev", "shop", "laravel-app", status::ACTIVE)
                .await;
        let i = idb::get(id).await.unwrap().unwrap();
        assert_eq!(deploy_attachments(&s, &i).await.unwrap(), Value::Null);
        let none = json!({"environment": [], "access": {"endpoints": [], "hosts": []}});
        for left in [Binding::Unresolved, Binding::To("reverb".into())] {
            wdb::bind(id, Side::Web, &left).await.unwrap();
            let carried = deploy_attachments(&s, &i).await.unwrap();
            assert_eq!(carried, none, "{left:?}");
            attach::bind_listener(id, Side::Web, "dev", &carried["access"])
                .await
                .unwrap();
            assert!(!wdb::unsettled(id).await.unwrap());
        }
        assert_eq!(deploy_attachments(&s, &i).await.unwrap(), Value::Null);
    }

    #[laravel::test(app = crate::app::testing)]
    async fn default_deploy_detaches_reverb_with_or_without_a_database(app: laravel::Application) {
        use crate::db::websockets as wdb;

        let s = crate::api::tests::state(&app).await;
        let now = Utc::now();
        db::insert_node("dev", "h", &["websocket".into()], now)
            .await
            .unwrap();
        db::set_role("dev", "websocket", "active", now)
            .await
            .unwrap();
        let id =
            crate::api::instances::tests::instance_on("dev", "shop", "laravel-app", status::ACTIVE)
                .await;
        let registry = wdb::create("shop", "shop-id", "shop-key", "test-reverb-secret", now)
            .await
            .unwrap()
            .unwrap();
        let ws = wdb::get("shop").await.unwrap().unwrap();
        wdb::record_node(&wdb::NodeRecord {
            node: "dev".into(),
            epoch: registry.epoch,
            revision: registry.revision,
            address: "10.0.0.1".into(),
            bridge_address: Some("10.253.0.1".into()),
            applied_at: now,
        })
        .await
        .unwrap();
        wdb::set_target(id, ws.id, now).await.unwrap();
        let mut i = idb::get(id).await.unwrap().unwrap();
        i.environment.extend(attach::REVERB_KEYS.map(|key| {
            (
                key.to_owned(),
                json!(if key == "REVERB_APP_SECRET" {
                    "test-reverb-secret"
                } else {
                    "value"
                }),
            )
        }));

        let sid = ddb::upsert_server("pg", "pgsql", "dev", "18", 5432, now)
            .await
            .unwrap()
            .unwrap();
        let did = ddb::insert_database(
            &ddb::NewDatabase {
                slug: "shop-dev",
                driver: "pgsql",
                server_id: sid,
                database: "shop_dev",
                locale: None,
                username: "shop_dev",
                password: "test-db-secret",
                acl_rules: None,
            },
            now,
        )
        .await
        .unwrap()
        .unwrap();
        for with_db in [false, true] {
            if with_db {
                ddb::set_database_status(did, "active", now).await.unwrap();
                ddb::set_target(id, "DB", did, now).await.unwrap();
                i.environment.extend([
                    ("DB_HOST".into(), json!("10.253.0.1")),
                    ("DB_PORT".into(), json!("5432")),
                    ("DB_PASSWORD".into(), json!("test-db-secret")),
                ]);
            }
            let detach = deploy_attachments(&s, &i).await.unwrap();
            let keys = detach["environment"]
                .as_array()
                .expect("the seed must detach Reverb");
            for key in attach::REVERB_KEYS {
                assert!(
                    keys.iter().any(|entry| entry["key"] == key),
                    "{key} with_db={with_db}"
                );
            }
            assert!(
                keys.contains(&json!({"key": "REVERB_APP_SECRET", "value": "test-reverb-secret"}))
            );
            assert_eq!(
                keys.iter().any(|entry| entry["key"] == "DB_PASSWORD"),
                with_db
            );
            assert_eq!(
                detach["access"]["hosts"],
                json!([
                    {"address": "10.253.0.1", "name": format!("reverb.{}", s.domain_suffix)}
                ])
            );
            let endpoints = detach["access"]["endpoints"].as_array().unwrap();
            assert!(
                endpoints.contains(&json!({"address": "10.253.0.1", "port": attach::REVERB_PORT}))
            );
            assert_eq!(
                endpoints.contains(&json!({"address": "10.253.0.1", "port": 5432})),
                with_db
            );
        }
    }

    /// A create or clone that fails while its node is offline must not leave a pending Route behind: it fails the Routes
    /// without the node, and an Instance destroy then deletes Routes that never went live, also offline.
    #[laravel::test(app = crate::app::testing)]
    async fn a_failed_create_on_an_offline_node_fails_its_routes(app: laravel::Application) {
        let s = crate::api::tests::state(&app).await;
        let now = Utc::now();
        db::insert_node("n1", "h", &[], now).await.unwrap();
        let pid = orbit_hub_test_support::project("shop").await;
        let i = idb::insert(
            &idb::NewInstance {
                project_id: pid,
                node: "n1".into(),
                worker_node: None,
                name: "default".into(),
                branch: None,
                root: None,
                domain: None,
                source_instance_id: None,
                environment: Map::new(),
            },
            now,
        )
        .await
        .unwrap();
        let mut ids = Vec::new();
        for (domain, status) in [("a.orbit", "pending"), ("b.orbit", "active")] {
            let id = rdb::insert(
                &rdb::NewRoute {
                    domain: domain.into(),
                    publication: "private".into(),
                    node: "n1".into(),
                    instance_id: Some(i.id),
                    web_root: None,
                    upstream: None,
                },
                now,
            )
            .await
            .unwrap()
            .unwrap();
            rdb::set_status(id, status, now).await.unwrap();
            ids.push(id);
        }
        withdraw_routes(&s, i.id, false, &Phases::default())
            .await
            .unwrap();
        for id in &ids {
            assert_eq!(rdb::get(*id).await.unwrap().unwrap().status, "failed");
        }
        assert!(rdb::served_on("n1").await.unwrap().is_empty());
        withdraw_routes(&s, i.id, true, &Phases::default())
            .await
            .unwrap();
        assert!(rdb::for_instance(i.id).await.unwrap().is_empty());
    }

    #[laravel::test(app = crate::app::testing)]
    async fn interrupted_instance_operations_fail_their_instance() {
        db::insert_node("n1", "h", &[], Utc::now()).await.unwrap();
        let pid = orbit_hub_test_support::project("shop").await;
        let i = idb::insert(
            &idb::NewInstance {
                project_id: pid,
                node: "n1".into(),
                worker_node: None,
                name: "default".into(),
                branch: None,
                root: None,
                domain: None,
                source_instance_id: None,
                environment: Map::new(),
            },
            Utc::now(),
        )
        .await
        .unwrap();
        let op = Operation {
            id: uuid::Uuid::new_v4(),
            node: "n1".into(),
            kind: CREATE.into(),
            input: json!({"instance_id": i.id}),
            status: db::Status::Failed,
            result: None,
            error: None,
            error_code: Some(orbit_proto::ACTION_FAILED.into()),
            created_at: Utc::now(),
            finished_at: None,
        };
        crate::operations::interrupt::release(&op).await.unwrap();
        assert_eq!(
            idb::get(i.id).await.unwrap().unwrap().status,
            status::FAILED
        );
    }

    #[laravel::test(app = crate::app::testing)]
    async fn default_skips_vite_preset_while_vp_dev_and_copies_get_dev_server_env(
        app: laravel::Application,
    ) {
        let _s = crate::api::tests::state(&app).await;
        let now = Utc::now();
        db::insert_node("n1", "h", &[], now).await.unwrap();
        let pid = orbit_hub_test_support::project("shop").await;
        let p = pdb::get_project_by_id(pid).await.unwrap().unwrap();
        let def_inst = idb::insert(
            &idb::NewInstance {
                project_id: pid,
                node: "n1".into(),
                worker_node: None,
                name: "default".into(),
                branch: Some("main".into()),
                root: None,
                domain: Some("shop.orbit".into()),
                source_instance_id: None,
                environment: Map::new(),
            },
            now,
        )
        .await
        .unwrap();
        let copy_inst = idb::insert(
            &idb::NewInstance {
                project_id: pid,
                node: "n1".into(),
                worker_node: None,
                name: "feature".into(),
                branch: Some("feature".into()),
                root: None,
                domain: Some("feature.shop.orbit".into()),
                source_instance_id: Some(def_inst.id),
                environment: Map::new(),
            },
            now,
        )
        .await
        .unwrap();
        for (inst, domain) in [
            (&def_inst, "shop.orbit"),
            (&copy_inst, "feature.shop.orbit"),
        ] {
            rdb::insert(
                &rdb::NewRoute {
                    domain: domain.into(),
                    publication: "private".into(),
                    node: "n1".into(),
                    instance_id: Some(inst.id),
                    web_root: None,
                    upstream: None,
                },
                now,
            )
            .await
            .unwrap();
        }
        for (id, name, preset, cmd) in [
            (
                "pp-vite",
                "vite",
                "vite",
                crate::presets::definition_command("vite").unwrap(),
            ),
            (
                "pp-vp",
                "vp-dev",
                "vp-dev",
                crate::presets::definition_command("vp-dev").unwrap(),
            ),
        ] {
            pdb::save_project_process(
                &pdb::ProjectProcess {
                    id: id.into(),
                    project_id: pid,
                    name: name.into(),
                    environments: vec!["development".into()],
                    spec: json!({
                        "runtime": "systemd",
                        "preset": preset,
                        "preset_version": 1,
                        "command": cmd,
                    })
                    .as_object()
                    .unwrap()
                    .clone(),
                },
                now,
            )
            .await
            .unwrap();
        }

        // Default Instance: skips `vite`, runs `vp-dev`. Its unit takes no domain: the container's instance.env holds
        // it, and names vp-dev as the dev server a domain change restarts.
        let def_target = process_target(&def_inst, &p, false).await.unwrap();
        let def_plan = jobs::plan_instance_processes(&def_target).await.unwrap();
        let def_names: Vec<&str> = def_plan.records.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(def_names, vec!["vp-dev"]);
        assert!(def_plan.records[0].spec.get("environment").is_none());
        let rendered = jobs::instance_params(&def_plan.records);
        assert!(rendered[0].get("environment").is_none(), "{rendered:?}");
        assert!(rendered[0].get("unset_environment").is_none());
        assert!(rendered[0].get("environment_file").is_none());
        jobs::apply_instance_plan(&def_plan, &json!([]))
            .await
            .unwrap();
        let env = jobs::dev_env(&def_inst).await.unwrap();
        assert_eq!(env["domain"], "shop.orbit");
        assert_eq!(
            env["dev_servers"],
            json!([{"process_id": def_plan.records[0].id, "name": "vp-dev"}])
        );

        // Copy Instance with both `vite` and `vp-dev`: refused with process.container_port_conflict.
        let conflict =
            jobs::plan_instance_processes(&process_target(&copy_inst, &p, false).await.unwrap())
                .await
                .unwrap_err();
        assert!(
            conflict
                .message()
                .starts_with("process.container_port_conflict"),
            "{conflict}"
        );

        // Removing `vp-dev` leaves only `vite`: the copy gets it under the same-origin base.
        pdb::delete_project_process("pp-vp").await.unwrap();
        let copy_target = process_target(&copy_inst, &p, false).await.unwrap();
        let copy_plan = jobs::plan_instance_processes(&copy_target).await.unwrap();
        let vite_rec = copy_plan
            .records
            .iter()
            .find(|r| r.name == "vite")
            .expect("copy gets vite preset");
        assert_eq!(
            vite_rec.spec["command"],
            json!([
                "/srv/workspace/node_modules/.bin/vite",
                "--host=0.0.0.0",
                "--port=5173",
                "--strictPort",
                "--base=/__orbit/vite/"
            ])
        );
        assert_eq!(
            jobs::dev_env(&copy_inst).await.unwrap()["domain"],
            "feature.shop.orbit"
        );

        // An earlier `vite` copy on a default Instance is scheduled for removal on next deploy.
        let stale_vite = crate::db::processes::insert_process(
            &crate::db::processes::NewProcess {
                node: "n1".into(),
                instance_id: Some(def_inst.id),
                project_process_id: Some("pp-vite".into()),
                name: "vite".into(),
                runtime: "systemd".into(),
                spec:
                    json!({"command": ["/srv/workspace/node_modules/.bin/vite"], "preset": "vite"})
                        .as_object()
                        .unwrap()
                        .clone(),
                desired_state: jobs::RUNNING.into(),
            },
            now,
        )
        .await
        .unwrap();
        let next_def =
            jobs::plan_instance_processes(&process_target(&def_inst, &p, false).await.unwrap())
                .await
                .unwrap();
        assert!(
            next_def.removing.iter().any(|r| r.id == stale_vite.id),
            "stale vite must be scheduled for removal: {:?}",
            next_def.removing
        );
        jobs::apply_instance_plan(&next_def, &json!([]))
            .await
            .unwrap();
        assert!(
            crate::db::processes::get_process(stale_vite.id)
                .await
                .unwrap()
                .is_none()
        );
    }
}
