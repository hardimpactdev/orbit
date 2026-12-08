//! Process Operations: `process.create`, `process.start`, `process.stop`, `process.restart` and
//! `process.destroy`. Each sends the agent one whole action and records its outcome on the
//! Process. An Instance's Process carries its `instance_id`, so the agent acts in that
//! Instance's container. `instance.create` and `instance.deploy` record an Instance's Processes
//! here ([`plan_instance_processes`]) and install them inside their own whole action.
//!
//! A production Instance's Process acts in its live release container (`"flavor": "production"`); the node takes the
//! release lock. Before its first release there is no live container: the change is only recorded, and the release
//! installs the Process as recorded, as every release installs the Instance's Processes.

use chrono::Utc;
use orbit_proto::{action, feature};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use super::{JobResult, current_operation, db_err, load_step, require_online, send_action};
use crate::{
    AppState,
    db::{
        self, instances as idb,
        processes::{self as pdb, NewProcess, Owner, Process},
        projects::ProjectProcess,
    },
    heartbeats::Features,
    presets,
};

/// Where a Process's unit lives.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    /// On its node, or in a development Instance's container.
    Direct,
    /// In a production Instance's live release.
    Live,
    /// A production Instance with no release yet: its first release installs the Process.
    Pending,
}

/// Where `p`'s unit lives.
pub async fn placement(p: &Process) -> Result<Placement, String> {
    let Some(id) = p.instance_id else {
        return Ok(Placement::Direct);
    };
    let i = idb::get(id)
        .await
        .map_err(db_err)?
        .ok_or_else(|| format!("instance {id} was removed"))?;
    Ok(match (i.is_production(), i.release_live.is_some()) {
        (false, _) => Placement::Direct,
        (true, true) => Placement::Live,
        (true, false) => Placement::Pending,
    })
}

/// The agent's params for `p` at `placement`: a live release's carry `"flavor": "production"`.
pub fn placed(mut params: Value, placement: Placement) -> Value {
    if placement == Placement::Live {
        params["flavor"] = json!("production");
    }
    params
}

/// What a change answers when the Process waits for its Instance's first release.
fn pending() -> Value {
    json!({"state": null, "release": "pending"})
}

/// The Process spec members the agent's `process.create` takes.
const AGENT_SPEC_KEYS: &[&str] = &[
    "command",
    "working_directory",
    "environment",
    "restart_policy",
    "required_mount_paths",
    "user",
    "environment_file",
];

/// The Process spec members the Gateway keeps on a systemd Process (from `process:create`,
/// `process:update`, and Project process planning).
pub const SPEC_KEYS: &[&str] = &[
    "command",
    "working_directory",
    "environment",
    "restart_policy",
    "required_mount_paths",
    "user",
    "environment_file",
    "restart_on_deploy",
    "health_check",
];

pub const RUNNING: &str = "running";
pub const STOPPED: &str = "stopped";

async fn load(id: i64) -> Result<Process, String> {
    pdb::get_process(id)
        .await
        .map_err(db_err)?
        .ok_or_else(|| format!("process {id} not found"))
}

async fn set_state(
    id: i64,
    status: &str,
    desired: Option<&str>,
    observed: Option<&str>,
) -> Result<(), String> {
    pdb::set_state(id, status, desired, observed, Utc::now())
        .await
        .map_err(db_err)
}

/// What a development Instance's Processes render Orbit's development-server environment from
/// (`SystemdProcessRenderer::environmentProjection`): the Instance's Route domains and whether it runs a dev-server
/// preset. A stored spec never holds the projected keys; [`create_params`] adds them when the unit renders, so a
/// domain change needs only a new render.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct DevProjection {
    /// The Instance's primary Route domain, when it has one.
    pub route_domain: Option<String>,
    /// Every active (or reserved pending) Route domain serving the Instance, for Vite's allowed hosts.
    pub route_domains: Vec<String>,
    /// Whether the Instance runs a dev-server preset Process (`ORBIT_DEV_SERVER_PORT`).
    pub has_dev_server: bool,
}

impl DevProjection {
    /// The projection of an Instance whose Processes are `records`, at `target`.
    pub fn planned(target: &InstanceTarget, records: &[Process]) -> Self {
        Self {
            route_domain: target.route_domain.clone(),
            route_domains: target.route_domains.clone(),
            has_dev_server: records
                .iter()
                .any(|p| presets::preset_of(&p.spec).is_some()),
        }
    }

    /// How `rendered_projection` records it.
    fn key(&self) -> String {
        serde_json::to_string(self).expect("a projection serializes")
    }
}

/// Records that `p`'s unit now renders with `dev`.
async fn mark_rendered(p: &Process, dev: Option<&DevProjection>) -> Result<(), String> {
    if p.instance_id.is_none() {
        return Ok(());
    }
    pdb::set_rendered_projection(p.id, dev.map(DevProjection::key).as_deref())
        .await
        .map_err(db_err)
}

/// Whether `p`'s unit was rendered with another projection than `dev`, the one it renders with now.
async fn render_stale(p: &Process, dev: &DevProjection) -> Result<bool, String> {
    Ok(pdb::rendered_projection(p.id).await.map_err(db_err)? != Some(dev.key()))
}

/// The projection Instance `instance_id`'s Processes render with now: `None` for a production Instance or one that
/// is gone.
pub async fn dev_projection(instance_id: i64) -> Result<Option<DevProjection>, String> {
    let Some(i) = idb::get(instance_id).await.map_err(db_err)? else {
        return Ok(None);
    };
    if i.is_production() {
        return Ok(None);
    }
    let (route_domain, route_domains) = super::instances::instance_route_domains(&i).await?;
    let records = pdb::list_processes(&Owner::Instance(instance_id), None, usize::MAX >> 1)
        .await
        .map_err(db_err)?;
    Ok(Some(DevProjection {
        route_domain,
        route_domains,
        has_dev_server: records
            .iter()
            .any(|p| presets::preset_of(&p.spec).is_some()),
    }))
}

/// The agent's `process.create` params, with Orbit's development-server environment projected for a development
/// Instance's Process (`dev`). They hold environment values: never log them.
///
/// `unset_environment` goes only to an agent that takes it (`features`): an older agent renders the unit without it.
pub fn create_params(
    features: &Features,
    p: &Process,
    start: bool,
    dev: Option<&DevProjection>,
) -> Value {
    let is_preset = presets::preset_of(&p.spec).is_some();
    let mut params = Map::new();
    if let Some(i) = p.instance_id {
        params.insert("instance_id".into(), json!(i));
    }
    params.insert("process_id".into(), json!(p.id));
    params.insert("name".into(), json!(p.name));
    params.insert("start".into(), json!(start));
    for key in AGENT_SPEC_KEYS {
        if is_preset && *key == "environment_file" {
            continue;
        }
        if let Some(v) = p.spec.get(*key).filter(|v| !v.is_null()) {
            params.insert((*key).into(), v.clone());
        }
    }
    if let Some(dev) = dev.filter(|_| p.instance_id.is_some()) {
        let mut env = params
            .remove("environment")
            .and_then(|v| match v {
                Value::Object(env) => Some(env),
                _ => None,
            })
            .unwrap_or_default();
        presets::project_environment(
            presets::preset_of(&p.spec),
            dev.has_dev_server,
            dev.route_domain.as_deref(),
            &dev.route_domains,
            &mut env,
        );
        if !env.is_empty() {
            params.insert("environment".into(), Value::Object(env));
        }
    }
    if is_preset && features.has(feature::PROCESS_UNSET_ENVIRONMENT) {
        if let Some(Value::Object(env)) = params.get_mut("environment") {
            for key in presets::UNSET_ENVIRONMENT {
                env.remove(key);
            }
            if env.is_empty() {
                params.remove("environment");
            }
        }
        params.insert(
            "unset_environment".into(),
            json!(presets::UNSET_ENVIRONMENT),
        );
    }
    Value::Object(params)
}

/// The projection `p` renders with: its development Instance's, or none.
async fn instance_projection(p: &Process) -> Result<Option<DevProjection>, String> {
    match p.instance_id {
        Some(id) => dev_projection(id).await,
        None => Ok(None),
    }
}

/// The agent's params that name the Process's unit or container: its id and name, its Instance, and `runtime: docker`
/// for a docker Process.
pub fn target(p: &Process) -> Value {
    let mut t = json!({"process_id": p.id, "name": p.name});
    if let Some(i) = p.instance_id {
        t["instance_id"] = json!(i);
    }
    if p.runtime == "docker" {
        t["runtime"] = json!("docker");
    }
    t
}

/// process.create: the agent installs the unit and starts it when `start` is set. The Process
/// becomes `active`, or `failed` (a later process:destroy cleans up what was installed).
pub async fn create(state: AppState, id: i64, start: bool) -> JobResult {
    let p = load(id).await?;
    install(&state, &p, start).await
}

async fn install(state: &AppState, p: &Process, start: bool) -> JobResult {
    let dev = instance_projection(p).await?;
    let res = match (placement(p).await, require_online(state, &p.node).await) {
        (Ok(Placement::Pending), _) => Ok(pending()),
        (Ok(at), Ok(())) => {
            let params = if p.runtime == "docker" {
                docker_params(p)
            } else {
                placed(
                    create_params(&state.features(&p.node), p, start, dev.as_ref()),
                    at,
                )
            };
            send_action(state, &p.node, action::PROCESS_CREATE, params).await
        }
        (Err(e), _) | (_, Err(e)) => Err(e),
    };
    let desired = if start { RUNNING } else { STOPPED };
    match &res {
        Ok(out) => {
            mark_rendered(p, dev.as_ref()).await?;
            set_state(p.id, "active", Some(desired), out["state"].as_str()).await?
        }
        Err(_) => set_state(p.id, "failed", None, None).await?,
    }
    let out = res.map_err(|e| format!("process {}: {e}", p.name))?;
    converge_dev_route(state, p).await?;
    Ok(out)
}

/// process.start, process.stop and process.restart: the agent changes the unit; the Process
/// becomes `active` and its desired state follows on success.
///
/// A start or restart of a development Instance's Process whose unit was rendered for another projection (its domain
/// changed while the Instance slept or the Process had failed) renders the unit again and starts it. The agent changes
/// nothing on an unchanged unit that already runs, so a restart whose render left the unit unchanged then sends
/// `process.restart` as well.
pub async fn control(state: AppState, id: i64, kind: &'static str) -> JobResult {
    let p = load(id).await?;
    let at = placement(&p).await?;
    let out = if at == Placement::Pending {
        pending()
    } else {
        require_online(&state, &p.node).await?;
        let dev = match kind {
            action::PROCESS_STOP => None,
            _ if p.runtime == "docker" => None,
            _ => instance_projection(&p).await?,
        };
        match dev {
            Some(dev) if render_stale(&p, &dev).await? => {
                let out = send_action(
                    &state,
                    &p.node,
                    action::PROCESS_CREATE,
                    placed(
                        create_params(&state.features(&p.node), &p, true, Some(&dev)),
                        at,
                    ),
                )
                .await?;
                mark_rendered(&p, Some(&dev)).await?;
                // The agent leaves an unchanged unit that already runs as it is, so a restart must still restart it.
                if kind == action::PROCESS_RESTART && out["changed"].as_bool() != Some(true) {
                    send_action(&state, &p.node, kind, placed(target(&p), at)).await?
                } else {
                    out
                }
            }
            _ => send_action(&state, &p.node, kind, placed(target(&p), at)).await?,
        }
    };
    let desired = if kind == action::PROCESS_STOP {
        STOPPED
    } else {
        RUNNING
    };
    set_state(id, "active", Some(desired), out["state"].as_str()).await?;
    converge_dev_route(&state, &p).await?;
    Ok(out)
}

/// When `p`'s Instance now runs another dev server than Caddy serves on its Routes (a dev-server preset entered or
/// left `running`), converges the node's Routes under the Route publication hold so `/__orbit/vite` follows (Orbit
/// publishes the dev route on the preset's start).
async fn converge_dev_route(state: &AppState, p: &Process) -> Result<(), String> {
    let Some(instance_id) = p.instance_id else {
        return Ok(());
    };
    if !crate::api::routes::dev_server_stale(instance_id)
        .await
        .map_err(db_err)?
    {
        return Ok(());
    }
    require_online(state, &p.node).await?;
    crate::api::routes::converge_held_step(state, &p.node, "route-dev-server", Some(instance_id))
        .await?;
    Ok(())
}

/// The agent's `process.create` params of a docker Process: its stored spec, its desired state, never `instance_id` (docker
/// Processes run on the node). They hold environment values: never log them.
pub fn docker_params(p: &Process) -> Value {
    let mut params = crate::api::processes::docker::agent_spec(&p.spec);
    params.insert("process_id".into(), json!(p.id));
    params.insert("name".into(), json!(p.name));
    params.insert("start".into(), json!(p.desired_state == RUNNING));
    Value::Object(params)
}

/// The agent's `process.update` params of a docker Process: `candidate`'s spec plus `previous`'s
/// `health_check` as `previous_health_check` so a rollback verifies the restored container with
/// its own health check. They hold environment values: never log them. An agent that does not take
/// `previous_health_check` (`features`) checks the restored container without it.
pub fn docker_update_params(features: &Features, previous: &Process, candidate: &Process) -> Value {
    let mut params = docker_params(candidate);
    if let Some(hc) = previous
        .spec
        .get("health_check")
        .filter(|v| !v.is_null() && features.has(feature::DOCKER_PREVIOUS_HEALTH_CHECK))
    {
        params["previous_health_check"] = hc.clone();
    }
    params
}

/// Whether changing `previous` to `candidate` alters any field the node agent applies to the unit
/// or container. Gateway-only fields (`restart_on_deploy`, `health_check`, `tool`, and similar)
/// need no node contact when the Process is already `active`.
fn agent_spec_changed(previous: &Process, candidate: &Process) -> bool {
    if previous.runtime == "docker" {
        let normalize = |spec: &Map<String, Value>| {
            let mut m = crate::api::processes::docker::agent_spec(spec);
            // `health_check` is evaluated only when the container itself is replaced; changing it
            // alone leaves the container spec (`orbit.process.spec`) unchanged.
            m.remove("health_check");
            if m.get("environment")
                .and_then(Value::as_object)
                .is_some_and(Map::is_empty)
            {
                m.remove("environment");
            }
            m
        };
        normalize(&previous.spec) != normalize(&candidate.spec)
    } else {
        let normalize = |p: &Process| {
            let mut v = create_params(&Features::all(&p.node), p, p.desired_state == RUNNING, None);
            if let Some(m) = v.as_object_mut() {
                if m.get("environment")
                    .and_then(Value::as_object)
                    .is_some_and(Map::is_empty)
                {
                    m.remove("environment");
                }
                if m.get("required_mount_paths")
                    .and_then(Value::as_array)
                    .is_some_and(Vec::is_empty)
                {
                    m.remove("required_mount_paths");
                }
            }
            v
        };
        normalize(previous) != normalize(candidate)
    }
}

/// process.update: sends the candidate spec stored encrypted in `operation_secrets` to the agent
/// and writes it (and any Tool change) to the Process record only when the agent reports success.
/// A systemd Process's unit converges through `process.create`; a docker Process's container is
/// replaced through `process.update`, or made through `process.create` when the Process is
/// `failed`. When an `active` Process changes only Gateway-side metadata
/// (`restart_on_deploy`, `health_check`, `tool`, and similar), the Gateway records the update
/// without contacting the node. The Process keeps its previous spec on any agent failure, and its
/// status follows [`update_outcome`].
pub async fn update(state: AppState, operation: Uuid, id: i64) -> JobResult {
    let p = load(id).await?;
    let payload = super::secret(operation).await?;
    let spec = payload["spec"]
        .as_object()
        .cloned()
        .ok_or_else(|| format!("operation {operation} holds no process spec"))?;
    let tool = payload
        .as_object()
        .and_then(|o| o.get("tool"))
        .map(Value::as_i64);
    let candidate = Process {
        spec: spec.clone(),
        ..p.clone()
    };
    if p.runtime != "docker" {
        let at = placement(&p).await?;
        if at == Placement::Pending {
            let out = pending();
            apply_update(id, &spec, tool, out["state"].as_str()).await?;
            return Ok(out);
        }
        if p.status == "active" && !agent_spec_changed(&p, &candidate) {
            apply_update(id, &spec, tool, p.runtime_status.as_deref()).await?;
            return Ok(json!({"changed": false, "state": p.runtime_status}));
        }
        require_online(&state, &p.node).await?;
        let dev = instance_projection(&p).await?;
        let res = send_action(
            &state,
            &p.node,
            action::PROCESS_CREATE,
            placed(
                create_params(
                    &state.features(&p.node),
                    &candidate,
                    p.desired_state == RUNNING,
                    dev.as_ref(),
                ),
                at,
            ),
        )
        .await;
        let (status, apply) = update_outcome(&p.status, &res);
        match &res {
            Ok(out) if apply => {
                mark_rendered(&p, dev.as_ref()).await?;
                apply_update(id, &spec, tool, out["state"].as_str()).await?
            }
            _ => set_state(id, &status, None, None).await?,
        }
        return res.map_err(|e| format!("process {}: {e}", p.name));
    }
    if p.status == "active" && !agent_spec_changed(&p, &candidate) {
        apply_update(id, &spec, tool, p.runtime_status.as_deref()).await?;
        return Ok(json!({"changed": false, "state": p.runtime_status}));
    }
    require_online(&state, &p.node).await?;
    // A failed Process may have no container (its create failed), and nothing healthy to switch
    // back to: `process.create` makes or converges the container, as for a systemd Process.
    if p.status == "failed" {
        let res = send_action(
            &state,
            &p.node,
            action::PROCESS_CREATE,
            docker_params(&candidate),
        )
        .await;
        match &res {
            Ok(out) => apply_update(id, &spec, tool, out["state"].as_str()).await?,
            Err(_) => set_state(id, "failed", None, None).await?,
        }
        return res.map_err(|e| format!("process {}: {e}", p.name));
    }
    let res = send_action(
        &state,
        &p.node,
        action::PROCESS_UPDATE,
        docker_update_params(&state.features(&p.node), &p, &candidate),
    )
    .await;
    let (status, apply) = update_outcome(&p.status, &res);
    if apply {
        let observed = res.as_ref().ok().and_then(|out| out["state"].as_str());
        apply_update(id, &spec, tool, observed).await?;
    } else {
        set_state(id, &status, None, None).await?;
    }
    res.map_err(|e| format!("process {}: {e}", p.name))
}

async fn apply_update(
    id: i64,
    spec: &Map<String, Value>,
    tool: Option<Option<i64>>,
    observed: Option<&str>,
) -> Result<(), String> {
    let now = Utc::now();
    laravel::db::transaction(async |_| {
        pdb::set_spec(id, spec, now).await?;
        if let Some(tool) = tool {
            let tool = match tool {
                Some(tid) if db::tools::get(tid).await?.is_none() => None,
                other => other,
            };
            db::tools::set_process_tool(id, tool).await?;
        }
        pdb::set_state(id, "active", None, observed, now).await
    })
    .await
    .map_err(db_err)
}

/// The agent's codes for a `process.create` or `process.update` that left the Process as it was: refused before any
/// change (a request, account, unit or target that does not pass its checks), or a replaced unit put back with its
/// previous state (`process.activation_failed`).
const UNCHANGED: &[&str] = &[
    "process.invalid",
    "process.candidate_invalid",
    "process.name_collision",
    "process.target_unavailable",
    "process.target_inactive",
    "process.activation_failed",
];

/// The record after a process:update: its status, and whether the candidate spec is committed
/// (only when the agent applied it). When the agent switched back to the previous container
/// (`process.upgrade_rolled_back`), the Process stays `active` with its previous spec. When it left
/// the unit or container as it was ([`UNCHANGED`]), the Process keeps its `previous` status and its
/// previous spec. Any other failure may have left it broken, so it becomes `failed`.
pub fn update_outcome(previous: &str, res: &JobResult) -> (String, bool) {
    let Err(e) = res else {
        return ("active".into(), true);
    };
    let code = e.split_once(':').map_or(e.as_str(), |(code, _)| code);
    if code == "process.upgrade_rolled_back" {
        ("active".into(), false)
    } else if UNCHANGED.contains(&code) {
        (previous.to_owned(), false)
    } else {
        ("failed".into(), false)
    }
}

const STEP_DESTROY_UNIT: &str = "forward.destroy_unit";
const STEP_DESTROY_ROUTE: &str = "forward.destroy_route";

/// process.destroy: the agent removes the unit; if a dev-server preset Process was removed from an
/// Instance with an active Route, the Process is marked inactive (`failed`/`stopped`) and Caddy
/// converges under the per-node Route publication hold before the Process row is deleted. Both
/// steps are checkpointed in `operation_steps` so a Gateway restart mid-converge resumes without
/// hitting "not found", and a failed converge keeps the Process row for retry.
pub async fn destroy(state: AppState, id: i64) -> JobResult {
    if let Some(done) = load_step(STEP_DESTROY_ROUTE).await? {
        pdb::delete_process(id).await.map_err(db_err)?;
        return Ok(done["out"].clone());
    }
    let unit_step = match load_step(STEP_DESTROY_UNIT).await? {
        Some(saved) => saved,
        None => {
            let p = load(id).await?;
            let had_dev_server =
                p.instance_id.is_some() && presets::dev_server_port(&p.spec).is_some();
            let at = placement(&p).await?;
            let out = if at == Placement::Pending {
                json!({"removed": false, "release": "pending"})
            } else {
                require_online(&state, &p.node).await?;
                send_action(
                    &state,
                    &p.node,
                    action::PROCESS_DESTROY,
                    placed(target(&p), at),
                )
                .await?
            };
            let converge = if had_dev_server && let Some(instance_id) = p.instance_id {
                pdb::dev_server_port_excluding(instance_id, Some(id))
                    .await
                    .map_err(db_err)?
                    .is_none()
                    && db::routes::for_instance(instance_id)
                        .await
                        .map_err(db_err)?
                        .iter()
                        .any(|r| r.status == "active")
            } else {
                false
            };
            let saved = json!({"out": out, "node": p.node, "converge": converge});
            let now = Utc::now();
            laravel::db::transaction(async |_| {
                if converge {
                    // Stop advertising this dev server before converging Caddy while keeping the
                    // row until the converge succeeds.
                    pdb::set_state(id, "failed", Some(STOPPED), None, now).await?;
                }
                if let Some(op) = current_operation() {
                    db::put_operation_step(op, STEP_DESTROY_UNIT, &saved, now).await?;
                }
                Ok(())
            })
            .await
            .map_err(db_err)?;
            saved
        }
    };
    if unit_step["converge"].as_bool() == Some(true) {
        let node = unit_step["node"]
            .as_str()
            .ok_or("process.destroy: checkpoint has no node")?;
        require_online(&state, node).await?;
        crate::api::routes::converge_held_step(&state, node, "route-dev-server", None).await?;
    }
    let out = unit_step["out"].clone();
    let now = Utc::now();
    laravel::db::transaction(async |_| {
        pdb::delete_process(id).await?;
        if let Some(op) = current_operation() {
            db::put_operation_step(op, STEP_DESTROY_ROUTE, &json!({"out": out}), now).await?;
        }
        Ok(())
    })
    .await
    .map_err(db_err)?;
    Ok(out)
}

/// Renders again each active Process of Instance `instance_id` whose unit was rendered for another projection: after
/// a Route domain change (`route:create`, `route:update`, `route:target:set`, `instance:rename`) and after a wake, so
/// `__VITE_ADDITIONAL_SERVER_ALLOWED_HOSTS`, `DEV_SERVER_ORIGIN`, `VITE_APP_URL` and `ORBIT_DEV_SERVER_*` follow the
/// Instance's domain. Only an active, awake development Instance has units to render; the agent rewrites and
/// restarts each stale unit. A sleeping Instance renders on its wake, a failed Process on its next start.
pub async fn sync_dev_server_environment(
    state: &AppState,
    instance_id: i64,
    step_prefix: &str,
) -> Result<usize, String> {
    match idb::get(instance_id).await.map_err(db_err)? {
        Some(i) if i.power == idb::power::AWAKE => render_stale_units(state, &i, step_prefix).await,
        _ => Ok(0),
    }
}

/// Renders again each active unit of development Instance `i` that was rendered for another projection, whatever
/// power the Instance has recorded: every wake path calls it once the container runs and before it records the
/// Instance `awake`, so a failed render leaves the Instance recorded asleep and its next visit wakes and renders again.
/// Each unit renders as the step `<step_prefix>-<process id>`.
pub async fn render_stale_units(
    state: &AppState,
    i: &idb::Instance,
    step_prefix: &str,
) -> Result<usize, String> {
    if i.is_production() || i.status != idb::status::ACTIVE {
        return Ok(0);
    }
    let instance_id = i.id;
    let Some(dev) = dev_projection(instance_id).await? else {
        return Ok(0);
    };
    let all = pdb::list_processes(&Owner::Instance(instance_id), None, usize::MAX >> 1)
        .await
        .map_err(db_err)?;
    let mut updated = 0usize;
    for p in all
        .iter()
        .filter(|p| p.status == "active" && p.runtime != "docker")
    {
        if !render_stale(p, &dev).await? {
            continue;
        }
        require_online(state, &i.node).await?;
        let out = super::send_step(
            state,
            &i.node,
            action::PROCESS_CREATE,
            &format!("{step_prefix}-{}", p.id),
            create_params(
                &state.features(&i.node),
                p,
                p.desired_state == RUNNING,
                Some(&dev),
            ),
        )
        .await?;
        mark_rendered(p, Some(&dev)).await?;
        pdb::set_state(p.id, "active", None, out["state"].as_str(), Utc::now())
            .await
            .map_err(db_err)?;
        updated += 1;
    }
    Ok(updated)
}

/// Which kind of Instance receives a Project process plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstanceRole {
    /// The Project's default development Instance: excluded from the `vite` preset (Orbit's
    /// `servesVite`), while `vp-dev` still runs on it.
    Default,
    /// A non-default development Instance (copy/clone): receives both `vite` and `vp-dev`.
    Copy,
    /// A production release Instance: receives `production` definitions, no dev-server projection.
    Production,
}

impl InstanceRole {
    /// The Project process environment name (`development` or `production`).
    pub fn environment(self) -> &'static str {
        match self {
            Self::Default | Self::Copy => "development",
            Self::Production => "production",
        }
    }

    /// Whether the Instance accepts the `vite` preset (Orbit's `servesVite`: false for a container
    /// default so its `public/hot` never breaks the default's own site).
    pub fn serves_vite(self) -> bool {
        self == Self::Copy
    }
}

/// Where an Instance's Processes go.
#[derive(Debug, Clone, PartialEq)]
pub struct InstanceTarget {
    pub instance_id: i64,
    pub node: String,
    pub project_id: i64,
    pub role: InstanceRole,
    /// The working directory of a Process whose Project process names none: the application
    /// folder in the container.
    pub application: String,
    /// The Instance's primary Route domain, when it has one, for dev-server environment projection.
    pub route_domain: Option<String>,
    /// All active (or reserved pending) Route domains serving the Instance, for Vite's allowed hosts.
    pub route_domains: Vec<String>,
    /// The default a copy was cloned from; none on a default or a production Instance. A copy keeps a Process stopped
    /// whose Project process is stopped on purpose there ([`plan_instance_processes`]).
    pub clone_source: Option<i64>,
    /// The plan is for `instance.create`, also a retry of one that failed: every copy, also one the failed attempt
    /// recorded, takes its desired state from the clone source again (Orbit's `forCreateRetry`). A deploy keeps each
    /// existing copy's own.
    pub for_create: bool,
}

/// Places an Instance Process's spec in its container, as Orbit's `ContainerProcesses::placed`,
/// `ProcessTargetResolver`, and `SystemdProcessRenderer.php:64` do: without a working directory it
/// runs in `application`, and non-preset Processes without an environment file read the
/// application's `.env` (APP_URL, DB_*, REVERB_* and the rest). Dev-server presets omit
/// `environment_file` so systemd never loads the app's `.env` into Vite.
pub fn place_in_container(spec: &mut Map<String, Value>, application: &str) {
    spec.entry("working_directory")
        .or_insert_with(|| json!(application));
    if presets::preset_of(spec).is_some() {
        spec.remove("environment_file");
    } else {
        spec.entry("environment_file")
            .or_insert_with(|| json!(format!("{application}/.env")));
    }
}

/// One Process to install from a Project process.
#[derive(Debug, Clone, PartialEq)]
pub struct Planned {
    pub project_process_id: String,
    pub name: String,
    pub spec: Map<String, Value>,
}

/// The Project processes an Instance of `role` gets, as Process specs placed in its container
/// ([`place_in_container`]). Their environment keeps no reserved key: Orbit's development-server environment is
/// projected when the unit renders ([`create_params`]). Container defaults skip the `vite` preset (Orbit's `servesVite`), while keeping
/// `vp-dev`. Docker Processes are not built yet, so a matching docker Project process refuses the
/// whole install before anything changes.
pub fn plan(
    definitions: &[ProjectProcess],
    role: InstanceRole,
    application: &str,
) -> Result<Vec<Planned>, String> {
    let environment = role.environment();
    let matching: Vec<&ProjectProcess> = definitions
        .iter()
        .filter(|d| {
            d.environments.iter().any(|e| e == environment)
                && (role.serves_vite() || presets::preset_of(&d.spec) != Some(presets::VITE))
        })
        .collect();
    let docker: Vec<&str> = matching
        .iter()
        .filter(|d| d.spec.get("runtime").and_then(Value::as_str) != Some("systemd"))
        .map(|d| d.name.as_str())
        .collect();
    if !docker.is_empty() {
        return Err(format!(
            "process.target_unsupported: only systemd Processes can be installed; docker Project processes: {}",
            docker.join(", ")
        ));
    }
    // Refuse dev-server container port conflicts (Orbit's ContainerProcesses::devServer /
    // gw:route_publication/container_site.rs).
    let dev_presets: Vec<(usize, &ProjectProcess)> = matching
        .iter()
        .enumerate()
        .filter(|(_, d)| presets::preset_of(&d.spec).is_some())
        .map(|(i, d)| (i, *d))
        .collect();
    if dev_presets.len() > 1 {
        let names: Vec<&str> = dev_presets.iter().map(|(_, d)| d.name.as_str()).collect();
        return Err(format!(
            "process.container_port_conflict: multiple dev-server preset Processes share port {}: {}",
            presets::CONTAINER_PORT,
            names.join(", ")
        ));
    }
    if let Some((preset_idx, preset_def)) = dev_presets.first().copied() {
        for (idx, other) in matching.iter().enumerate() {
            if idx != preset_idx
                && presets::uses_container_port(&other.spec, presets::CONTAINER_PORT)
            {
                return Err(format!(
                    "process.container_port_conflict: Process {} conflicts with dev-server preset {} on port {}",
                    other.name,
                    preset_def.name,
                    presets::CONTAINER_PORT
                ));
            }
        }
    }
    matching
        .into_iter()
        .map(|d| {
            let mut spec: Map<String, Value> = SPEC_KEYS
                .iter()
                .filter_map(|k| {
                    d.spec
                        .get(*k)
                        .filter(|v| !v.is_null())
                        .map(|v| ((*k).to_owned(), v.clone()))
                })
                .collect();
            place_preset(d, &mut spec, application)?;
            place_in_container(&mut spec, application);
            // The stored spec keeps only the definition's own environment; the reserved keys Orbit projects go in
            // when the unit renders ([`create_params`]).
            if let Some(Value::Object(env)) = spec.get_mut("environment") {
                presets::strip_reserved(env);
                if env.is_empty() {
                    spec.remove("environment");
                }
            }
            Ok(Planned {
                project_process_id: d.id.clone(),
                name: d.name.clone(),
                spec,
            })
        })
        .collect()
}

/// A preset Project process runs its preset's command placed in the container (Orbit's
/// `attributesForDefinition`); [`place_in_container`] then gives it the application's folder and
/// `.env`. A preset Project process with any other command is refused.
fn place_preset(
    d: &ProjectProcess,
    spec: &mut Map<String, Value>,
    application: &str,
) -> Result<(), String> {
    let Some(preset) = d.spec.get("preset").and_then(Value::as_str) else {
        return Ok(());
    };
    match (
        presets::definition_command(preset),
        presets::container_command(preset, application),
    ) {
        (Some(canonical), Some(placed)) if d.spec.get("command") == Some(&canonical) => {
            spec.insert("command".into(), placed);
            spec.insert("preset".into(), json!(preset));
            if let Some(version) = d.spec.get("preset_version").filter(|v| !v.is_null()) {
                spec.insert("preset_version".into(), version.clone());
            }
            Ok(())
        }
        _ => Err(format!(
            "process.container_command_unsupported: Project process {} has a custom preset command",
            d.name
        )),
    }
}

/// An Instance's Processes for a create or deploy: the plan that travels with the whole action's order.
#[derive(Debug, Default)]
pub struct InstancePlan {
    /// One per matching Project process, with its current spec, then the Instance's own Processes, made by
    /// `process:create`; the whole action installs them all and removes every other unit.
    pub records: Vec<Process>,
    /// Records whose Project process went or no longer matches: their units go with the action, then the records.
    pub removing: Vec<Process>,
    /// The development-server projection the records render with; none on a production Instance.
    pub dev: Option<DevProjection>,
}

/// Plans an Instance's Processes from its Project processes, as Orbit's deploy does
/// (`InstantiateProjectRuntimeDefinitionsAction`): matches existing copies by `project_process_id`
/// first (so renames, name reuse, and swaps keep each copy's record), refuses any name held by an
/// Instance's own Process, lets a new Project process take over an unclaimed retired copy of the
/// same name, and reserves a `creating` record for every remaining new Project process.
///
/// A new or taken-over copy runs, except on a copy whose clone source holds a copy of the same Project process with
/// desired state `stopped`: then it is recorded `stopped`, and the action installs its unit without starting it, as
/// Orbit's `desiredFor`. A copy the Instance already has keeps its own desired state on a deploy; a create
/// ([`InstanceTarget::for_create`]) sets it from the clone source again, so a retry follows the default as it is now.
///
/// Planning runs inside one transaction (all-or-nothing: a conflict or DB error leaks no `creating`
/// rows) and changes one thing only: each new Process is recorded `creating`, because its id names
/// its unit. Every other change waits for the action's result ([`apply_instance_plan`],
/// [`abandon_instance_plan`]).
pub async fn plan_instance_processes(target: &InstanceTarget) -> Result<InstancePlan, String> {
    let owner = Owner::Instance(target.instance_id);
    let definitions =
        db::projects::list_project_processes(target.project_id, None, usize::MAX >> 1)
            .await
            .map_err(db_err)?;
    let planned = plan(&definitions, target.role, &target.application)?;
    laravel::db::transaction(async |_| {
        let existing = pdb::list_processes(&owner, None, usize::MAX >> 1).await?;
        let stopped_at_source = match target.clone_source {
            Some(source) => {
                pdb::list_processes(&Owner::Instance(source), None, usize::MAX >> 1).await?
            }
            None => Vec::new(),
        };
        let desired_for = |project_process_id: &str| {
            let stopped = stopped_at_source.iter().any(|p| {
                p.project_copy
                    && p.project_process_id.as_deref() == Some(project_process_id)
                    && p.desired_state == STOPPED
            });
            if stopped { STOPPED } else { RUNNING }
        };
        // Check own-Process name collisions before inserting anything so planning is all-or-nothing.
        for item in &planned {
            if existing
                .iter()
                .any(|p| !p.project_copy && p.name == item.name)
            {
                return Ok(Err(format!(
                    "process.name_taken: the Instance already has a Process named {}",
                    item.name
                )));
            }
        }
        // Check dev-server port 5173 conflicts against the Instance's own Processes before
        // inserting any creating rows so planning stays all-or-nothing.
        if let Some(preset_item) = planned
            .iter()
            .find(|item| presets::dev_server_port(&item.spec).is_some())
        {
            for own in existing.iter().filter(|p| !p.project_copy) {
                if presets::preset_of(&own.spec).is_some()
                    || presets::uses_container_port(&own.spec, presets::CONTAINER_PORT)
                {
                    return Ok(Err(format!(
                        "process.container_port_conflict: Process {} conflicts with dev-server preset {} on port {}",
                        own.name,
                        preset_item.name,
                        presets::CONTAINER_PORT
                    )));
                }
            }
        }
        let mut claimed = std::collections::BTreeSet::new();
        // Pass 1: match by `project_process_id` first (Orbit's `source_definition_id`).
        let mut matched: Vec<Option<Process>> = Vec::with_capacity(planned.len());
        for item in &planned {
            let by_id = existing.iter().find(|p| {
                !claimed.contains(&p.id)
                    && p.project_process_id.as_deref() == Some(item.project_process_id.as_str())
            });
            if let Some(p) = by_id {
                claimed.insert(p.id);
                let desired_state = if target.for_create {
                    desired_for(&item.project_process_id).into()
                } else {
                    p.desired_state.clone()
                };
                matched.push(Some(Process {
                    name: item.name.clone(),
                    spec: item.spec.clone(),
                    desired_state,
                    ..p.clone()
                }));
            } else {
                matched.push(None);
            }
        }
        // Pass 2: for unmatched planned definitions, take over an unclaimed retired project copy of
        // the same name, or reserve a fresh `creating` row.
        let now = Utc::now();
        let mut records = Vec::with_capacity(planned.len());
        for (item, slot) in planned.into_iter().zip(matched) {
            let p = match slot {
                Some(p) => p,
                None => {
                    let retired = existing.iter().find(|p| {
                        !claimed.contains(&p.id) && p.project_copy && p.name == item.name
                    });
                    let desired = desired_for(&item.project_process_id);
                    if let Some(p) = retired {
                        claimed.insert(p.id);
                        Process {
                            project_process_id: Some(item.project_process_id),
                            name: item.name,
                            spec: item.spec,
                            desired_state: desired.into(),
                            ..p.clone()
                        }
                    } else {
                        pdb::insert_process(
                            &NewProcess {
                                node: target.node.clone(),
                                instance_id: Some(target.instance_id),
                                project_process_id: Some(item.project_process_id),
                                name: item.name,
                                runtime: "systemd".into(),
                                spec: item.spec,
                                desired_state: desired.into(),
                            },
                            now,
                        )
                        .await?
                    }
                }
            };
            records.push(p);
        }
        // Pass 3: unclaimed retired project copies go; Instance's own Processes stay.
        let mut removing = Vec::new();
        for p in existing {
            if claimed.contains(&p.id) {
                continue;
            }
            if p.project_copy {
                removing.push(p);
            } else {
                records.push(p);
            }
        }
        let dev = (target.role != InstanceRole::Production)
            .then(|| DevProjection::planned(target, &records));
        Ok(Ok(InstancePlan {
            records,
            removing,
            dev,
        }))
    })
    .await
    .map_err(db_err)?
}

/// The whole action's params for the Instance's Processes: `process.create` params, with `start` the desired state and
/// `dev` projected onto a development Instance's, for an agent that takes `features`.
pub fn instance_params(
    features: &Features,
    records: &[Process],
    dev: Option<&DevProjection>,
) -> Vec<Value> {
    records
        .iter()
        .map(|p| create_params(features, p, p.desired_state == RUNNING, dev))
        .collect()
}

/// What a deploy or rollback's whole action did to the Instance's Processes.
#[derive(Debug, Clone, Copy)]
pub enum Outcome<'a> {
    /// The action installed and started the planned units (the new release serves, or the dev deploy succeeded). Holds
    /// the agent's `started` array, or `Value::Null` when a production release switched and a later phase failed.
    Installed(&'a Value),
    /// The serving container did not change (a deploy or rollback failed before switching).
    Unchanged,
}

/// Records an Instance deploy or rollback's Process outcome inside the caller's transaction:
///
/// - [`Outcome::Installed`]: every planned Process takes its planned spec and becomes `active` with the state the
///   agent saw (`started` lists the ones it started), and every `removing` Process is deleted. Answers the removed
///   names.
/// - [`Outcome::Unchanged`]: existing records stay as they were, and only the `creating` rows that
///   [`plan_instance_processes`] inserted for Project processes are deleted. Answers an empty list.
pub async fn record_result(
    plan: &InstancePlan,
    outcome: Outcome<'_>,
) -> crate::db::Result<Vec<String>> {
    match outcome {
        Outcome::Installed(started) => apply_instance_plan(plan, started).await,
        Outcome::Unchanged => {
            for p in &plan.records {
                if p.status == "creating" && p.project_process_id.is_some() {
                    pdb::delete_process(p.id).await?;
                }
            }
            Ok(Vec::new())
        }
    }
}

/// After the whole action passed (a deploy that moved to a new commit or found none): removed
/// records go first, existing project copies park their names so renames and swaps never collide,
/// then each planned Process takes its planned name and spec and becomes `active` with the state
/// the agent saw (`started` lists the ones it started). Answers the removed names. Run it in the
/// transaction that records the rest of the action's result.
pub async fn apply_instance_plan(
    plan: &InstancePlan,
    started: &Value,
) -> crate::db::Result<Vec<String>> {
    let now = Utc::now();
    let mut names = Vec::new();
    for p in &plan.removing {
        pdb::delete_process(p.id).await?;
        names.push(p.name.clone());
    }
    for p in &plan.records {
        if p.project_copy && p.status != "creating" {
            pdb::park_name(p.id).await?;
        }
    }
    for p in &plan.records {
        let observed = started.as_array().and_then(|all| {
            all.iter()
                .find(|i| i["process_id"].as_i64() == Some(p.id))
                .and_then(|i| i["state"].as_str())
        });
        let observed = observed.unwrap_or(if p.desired_state == RUNNING {
            "unknown"
        } else {
            "inactive"
        });
        pdb::set_planned(p, now).await?;
        pdb::set_state(p.id, "active", None, Some(observed), now).await?;
        pdb::set_rendered_projection(p.id, plan.dev.as_ref().map(DevProjection::key).as_deref())
            .await?;
    }
    Ok(names)
}

/// After a failed deploy, the records stay as they were: the Processes this plan recorded `creating` for a Project
/// process go again in one transaction, and nothing else changes. A unit the action already installed for one goes
/// with the next deploy, which removes every unit its order does not list.
pub async fn abandon_instance_plan(plan: &InstancePlan) -> Result<(), String> {
    laravel::db::transaction(async |_| record_result(plan, Outcome::Unchanged).await)
        .await
        .map_err(db_err)?;
    Ok(())
}

/// After a failed create: the Instance is `failed`, and so is each of its Processes. Removed
/// copies go first and existing project copies park their names before applying planned renames,
/// so a failed create retry that renamed a Project process and reused its old name never trips
/// `processes_instance_name`.
pub async fn fail_instance_plan(plan: &InstancePlan) -> Result<(), String> {
    let now = Utc::now();
    laravel::db::transaction(async |_| {
        for p in &plan.removing {
            pdb::delete_process(p.id).await?;
        }
        for p in &plan.records {
            if p.project_copy {
                pdb::park_name(p.id).await?;
            }
        }
        for p in &plan.records {
            if p.project_copy {
                pdb::set_planned(p, now).await?;
            }
            pdb::set_state(p.id, "failed", None, None, now).await?;
        }
        Ok(())
    })
    .await
    .map_err(db_err)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rolled_back_docker_update_keeps_the_previous_image_running() {
        let outcome = |res: JobResult| {
            let (status, apply) = update_outcome("active", &res);
            (status, apply)
        };
        assert_eq!(
            outcome(Ok(json!({"outcome": "applied"}))),
            ("active".into(), true)
        );
        assert_eq!(
            outcome(Err("process.upgrade_rolled_back: svc exited".into())),
            ("active".into(), false)
        );
        assert_eq!(
            outcome(Err("process.rollback_failed: gone".into())),
            ("failed".into(), false)
        );
    }

    /// The agent refused the update before it touched the container (a mount its Docker rule refuses): the healthy
    /// Process stays as it was, and a failed one stays failed.
    #[test]
    fn a_docker_update_the_agent_refuses_keeps_the_process_as_it_was() {
        let refused = || -> JobResult {
            Err("process.invalid: the Process request does not pass its checks (replace: docker.mount_invalid)".into())
        };
        assert_eq!(
            update_outcome("active", &refused()),
            ("active".into(), false)
        );
        assert_eq!(
            update_outcome("failed", &refused()),
            ("failed".into(), false)
        );
    }

    /// A systemd update the agent refused before any change, or whose previous unit it put back, keeps the Process as
    /// it was; one that may have left the unit broken marks it failed.
    #[test]
    fn a_systemd_update_the_agent_refused_or_undid_keeps_the_process_as_it_was() {
        for code in [
            "process.invalid",
            "process.candidate_invalid",
            "process.name_collision",
            "process.target_inactive",
            "process.activation_failed",
        ] {
            let res: JobResult = Err(format!("{code}: why (step x, exit 1)"));
            assert_eq!(
                update_outcome("active", &res),
                ("active".into(), false),
                "{code}"
            );
            assert_eq!(
                update_outcome("stopped", &res),
                ("stopped".into(), false),
                "{code}"
            );
        }
        for code in [
            "process.start_failed",
            "process.converge_failed",
            "process.rollback_failed",
            "process.recovery_required",
        ] {
            let res: JobResult = Err(format!("{code}: why (step x, exit 1)"));
            assert_eq!(
                update_outcome("active", &res),
                ("failed".into(), false),
                "{code}"
            );
        }
    }

    #[test]
    fn docker_update_params_carries_previous_health_check_for_rollback() {
        let make = |hc: Option<Value>| {
            let mut spec = Map::new();
            spec.insert(
                "image".into(),
                json!(
                    "redis@sha256:1111111111111111111111111111111111111111111111111111111111111111"
                ),
            );
            if let Some(hc) = hc {
                spec.insert("health_check".into(), hc);
            }
            Process {
                id: 7,
                node: "n1".into(),
                instance_id: None,
                project_process_id: None,
                project_copy: false,
                name: "redis".into(),
                runtime: "docker".into(),
                spec,
                desired_state: RUNNING.into(),
                status: "active".into(),
                runtime_status: Some("running".into()),
                created_at: Utc::now(),
                updated_at: Utc::now(),
            }
        };
        let old_hc = json!({"command": ["old-check"], "timeout_seconds": 10});
        let new_hc = json!({"command": ["new-check"], "timeout_seconds": 15});
        let params = docker_update_params(
            &Features::all("n"),
            &make(Some(old_hc.clone())),
            &make(Some(new_hc.clone())),
        );
        assert_eq!(params["health_check"], new_hc);
        assert_eq!(params["previous_health_check"], old_hc);

        // When previous had no health_check, previous_health_check is omitted.
        let params = docker_update_params(
            &Features::all("n"),
            &make(None),
            &make(Some(new_hc.clone())),
        );
        assert_eq!(params["health_check"], new_hc);
        assert!(params.get("previous_health_check").is_none());

        // When candidate clears health_check, previous_health_check still travels for rollback.
        let params = docker_update_params(
            &Features::all("n"),
            &make(Some(old_hc.clone())),
            &make(None),
        );
        assert!(params.get("health_check").is_none());
        assert_eq!(params["previous_health_check"], old_hc);
        // An agent from before `previous_health_check` checks the restored container without it.
        let params = docker_update_params(
            &Features::of("n", None),
            &make(Some(old_hc.clone())),
            &make(Some(new_hc.clone())),
        );
        assert!(params.get("previous_health_check").is_none());
        assert_eq!(
            crate::bus::fake::old_agent::refusal(action::PROCESS_UPDATE, &params),
            None
        );
    }
    use crate::api::tests::state;
    use laravel::Application;

    fn definition(name: &str, envs: &[&str], spec: Value) -> ProjectProcess {
        ProjectProcess {
            id: format!("id-{name}"),
            project_id: 1,
            name: name.into(),
            environments: envs.iter().map(|e| (*e).to_owned()).collect(),
            spec: spec.as_object().unwrap().clone(),
        }
    }

    #[test]
    fn plan_takes_matching_systemd_definitions_placed_in_the_container() {
        let defs = [
            definition(
                "queue",
                &["development", "production"],
                json!({"runtime": "systemd", "command": ["php", "artisan", "queue:work"],
                       "environment": {"A": "x"}, "environment_file": "/srv/workspace/.env",
                       "preset_version": 1, "restart_on_deploy": true, "user": null}),
            ),
            definition(
                "reverb",
                &["development"],
                json!({"runtime": "systemd", "command": ["php"], "working_directory": "/srv/workspace/x"}),
            ),
            definition(
                "prod-only",
                &["production"],
                json!({"runtime": "docker", "image": "r", "command": ["x"]}),
            ),
        ];
        let planned = plan(&defs, InstanceRole::Default, "/srv/workspace").unwrap();
        assert_eq!(planned.len(), 2);
        assert_eq!(planned[0].name, "queue");
        assert_eq!(planned[0].project_process_id, "id-queue");
        assert_eq!(
            Value::Object(planned[0].spec.clone()),
            json!({"command": ["php", "artisan", "queue:work"], "environment": {"A": "x"},
                   "environment_file": "/srv/workspace/.env", "restart_on_deploy": true,
                   "working_directory": "/srv/workspace"})
        );
        assert_eq!(
            planned[1].spec["working_directory"],
            json!("/srv/workspace/x")
        );
        // Without its own environment file a Process reads the application's `.env`.
        assert_eq!(
            planned[1].spec["environment_file"],
            json!("/srv/workspace/.env")
        );
        let err = plan(&defs, InstanceRole::Production, "/srv/workspace").unwrap_err();
        assert!(err.starts_with("process.target_unsupported"), "{err}");
        assert!(err.contains("prod-only"));
    }

    /// A production Instance's Processes read the release's application `.env` too.
    #[test]
    fn a_production_process_reads_the_application_env() {
        let defs = [definition(
            "worker",
            &["production"],
            json!({
                "runtime": "systemd",
                "command": ["/usr/local/bin/worker"],
                "health_check": {"command": ["pgrep", "-f", "worker"], "timeout_seconds": 10},
            }),
        )];
        let planned = plan(&defs, InstanceRole::Production, "/srv/workspace/app").unwrap();
        assert_eq!(
            Value::Object(planned[0].spec.clone()),
            json!({"command": ["/usr/local/bin/worker"],
                   "health_check": {"command": ["pgrep", "-f", "worker"], "timeout_seconds": 10},
                   "working_directory": "/srv/workspace/app",
                   "environment_file": "/srv/workspace/app/.env"})
        );
        // Agent process.create params omit health_check (CreateInput uses deny_unknown_fields).
        let p = Process {
            id: 9,
            node: "prod".into(),
            instance_id: Some(4),
            project_process_id: Some("id-worker".into()),
            project_copy: true,
            name: "worker".into(),
            runtime: "systemd".into(),
            spec: planned[0].spec.clone(),
            desired_state: RUNNING.into(),
            status: "active".into(),
            runtime_status: Some("active".into()),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        assert!(
            create_params(&Features::all("n"), &p, true, None)
                .get("health_check")
                .is_none()
        );
    }

    #[test]
    fn plan_places_preset_commands_in_the_container() {
        let vite = definition(
            "vite",
            &["development"],
            json!({"runtime": "systemd", "preset": "vite", "preset_version": 1,
                   "environment": {"VITE_DEV_SERVER_CERT": "/bad/cert", "VITE_DEV_SERVER_KEY": "/bad/key"},
                   "command": ["vite", "--host=0.0.0.0", "--port=5173", "--strictPort"]}),
        );
        let vp = definition(
            "vp-dev",
            &["development"],
            json!({"runtime": "systemd", "preset": "vp-dev", "preset_version": 1,
                   "restart_policy": "on-failure", "environment_file": "/srv/workspace/apps/.env",
                   "command": ["vp", "dev", "--host=0.0.0.0", "--port=${ORBIT_DEV_SERVER_PORT}",
                               "--strictPort", "--base=/__orbit/vite/"]}),
        );
        let planned_vite = plan(
            std::slice::from_ref(&vite),
            InstanceRole::Copy,
            "/srv/workspace",
        )
        .unwrap();
        assert_eq!(
            Value::Object(planned_vite[0].spec.clone()),
            json!({"command": ["/srv/workspace/node_modules/.bin/vite", "--host=0.0.0.0",
                               "--port=5173", "--strictPort", "--base=/__orbit/vite/"],
                   "preset": "vite",
                   "preset_version": 1,
                   "working_directory": "/srv/workspace"})
        );
        let planned_vp = plan(
            std::slice::from_ref(&vp),
            InstanceRole::Copy,
            "/srv/workspace",
        )
        .unwrap();
        assert_eq!(
            Value::Object(planned_vp[0].spec.clone()),
            json!({"command": ["vp", "dev", "--host=0.0.0.0", "--port=5173", "--strictPort",
                               "--base=/__orbit/vite/"],
                   "preset": "vp-dev",
                   "preset_version": 1,
                   "restart_policy": "on-failure",
                   "working_directory": "/srv/workspace"})
        );
        // Agent params for a preset omit environment_file and unset VITE_DEV_SERVER_CERT/KEY.
        let fake_proc = Process {
            id: 7,
            node: "n1".into(),
            instance_id: Some(3),
            project_process_id: Some("id-vp-dev".into()),
            project_copy: true,
            name: "vp-dev".into(),
            runtime: "systemd".into(),
            spec: planned_vp[0].spec.clone(),
            desired_state: RUNNING.into(),
            status: "active".into(),
            runtime_status: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        // The unit renders Orbit's development-server environment from the Instance's Routes.
        let dev = DevProjection {
            route_domain: Some("shop.orbit".into()),
            route_domains: vec!["shop.orbit".into()],
            has_dev_server: true,
        };
        let agent_params = create_params(&Features::all("n"), &fake_proc, true, Some(&dev));
        assert_eq!(
            agent_params["environment"],
            json!({
                "DEV_SERVER_ORIGIN": "https://shop.orbit/__orbit/vite",
                "ORBIT_DEV_SERVER_ORIGIN": "https://shop.orbit/__orbit/vite",
                "ORBIT_DEV_SERVER_HOST": "shop.orbit",
                "ORBIT_DEV_SERVER_PATH": "/__orbit/vite",
                "ORBIT_DEV_SERVER_PORT": "5173",
                "__VITE_ADDITIONAL_SERVER_ALLOWED_HOSTS": "shop.orbit"
            })
        );
        let vite_proc = Process {
            spec: planned_vite[0].spec.clone(),
            ..fake_proc.clone()
        };
        assert_eq!(
            create_params(&Features::all("n"), &vite_proc, true, Some(&dev))["environment"],
            json!({
                "DEV_SERVER_ORIGIN": "https://shop.orbit/__orbit/vite",
                "VITE_APP_URL": "https://shop.orbit",
                "ORBIT_DEV_SERVER_ORIGIN": "https://shop.orbit/__orbit/vite",
                "ORBIT_DEV_SERVER_HOST": "shop.orbit",
                "ORBIT_DEV_SERVER_PATH": "/__orbit/vite",
                "ORBIT_DEV_SERVER_PORT": "5173",
                "__VITE_ADDITIONAL_SERVER_ALLOWED_HOSTS": "shop.orbit"
            })
        );
        assert!(agent_params.get("environment_file").is_none());
        assert_eq!(
            agent_params["unset_environment"],
            json!(["VITE_DEV_SERVER_CERT", "VITE_DEV_SERVER_KEY"])
        );
        // An agent from before `unset_environment` renders the preset's unit without it, as it always did.
        let old = create_params(&Features::of("n", None), &fake_proc, true, Some(&dev));
        assert!(old.get("unset_environment").is_none(), "{old}");
        assert_eq!(
            crate::bus::fake::old_agent::refusal(action::PROCESS_CREATE, &old),
            None
        );
        // Default Instance excludes vite and keeps vp-dev.
        let default_planned =
            plan(&[vite.clone(), vp], InstanceRole::Default, "/srv/workspace").unwrap();
        assert_eq!(default_planned.len(), 1);
        assert_eq!(default_planned[0].name, "vp-dev");
        let mut custom = vite;
        custom
            .spec
            .insert("command".into(), json!(["vite", "--port=1"]));
        assert!(
            plan(&[custom], InstanceRole::Copy, "/srv/workspace")
                .unwrap_err()
                .starts_with("process.container_command_unsupported")
        );
    }

    fn process(instance_id: Option<i64>) -> Process {
        Process {
            id: 3,
            node: "n".into(),
            instance_id,
            project_process_id: None,
            project_copy: false,
            name: "web".into(),
            runtime: "systemd".into(),
            spec: json!({"command": ["/bin/true"], "user": null, "keep_alive": true})
                .as_object()
                .unwrap()
                .clone(),
            desired_state: RUNNING.into(),
            status: "creating".into(),
            runtime_status: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    #[test]
    fn params_carry_only_unit_members_and_the_instance() {
        assert_eq!(
            create_params(&Features::all("n"), &process(None), true, None),
            json!({"process_id": 3, "name": "web", "start": true, "command": ["/bin/true"]})
        );
        assert_eq!(
            target(&process(None)),
            json!({"process_id": 3, "name": "web"})
        );
        // An Instance's Process names its Instance, so the agent acts in its container.
        assert_eq!(
            create_params(&Features::all("n"), &process(Some(9)), false, None),
            json!({"instance_id": 9, "process_id": 3, "name": "web", "start": false,
                   "command": ["/bin/true"]})
        );
        assert_eq!(
            target(&process(Some(9))),
            json!({"instance_id": 9, "process_id": 3, "name": "web"})
        );
    }

    #[laravel::test(app = crate::app::testing)]
    async fn a_plan_changes_records_only_when_applied(app: Application) {
        let _s = state(&app).await;
        db::insert_node("n1", "h", &[], Utc::now()).await.unwrap();
        crate::db::sql(
            "INSERT INTO projects (id, name, slug, code, type, source_access, created_at, updated_at)
             VALUES (1, 'A', 'a', 'AAA', 'generic', 'none', 't', 't');
             INSERT INTO instances (id, project_id, node, name, status, created_at, updated_at)
             VALUES (9, 1, 'n1', 'default', 'active', 't', 't');",
        )
        .unwrap()
        .unprepared()
        .await
        .unwrap();
        let save = |name: &'static str, command: &'static str| async move {
            db::projects::save_project_process(
                &definition(
                    name,
                    &["development"],
                    json!({"runtime": "systemd", "command": [command]}),
                ),
                Utc::now(),
            )
            .await
            .unwrap();
        };
        save("web", "/bin/true").await;
        save("queue", "/bin/true").await;
        let target = InstanceTarget {
            instance_id: 9,
            node: "n1".into(),
            project_id: 1,
            role: InstanceRole::Default,
            application: "/srv/workspace".into(),
            route_domain: None,
            route_domains: Vec::new(),
            clone_source: None,
            for_create: false,
        };
        let get = |id: i64| async move { pdb::get_process(id).await.unwrap() };
        // A new Process is recorded `creating` for its id; an abandoned plan takes it away again.
        let first = plan_instance_processes(&target).await.unwrap();
        assert_eq!(first.records.len(), 2);
        assert!(first.removing.is_empty());
        assert_eq!(first.records[0].status, "creating");
        assert_eq!(
            first.records[0].spec["working_directory"],
            json!("/srv/workspace")
        );
        abandon_instance_plan(&first).await.unwrap();
        assert!(get(first.records[0].id).await.is_none());
        // Applied: every planned Process is active with what the agent saw.
        let first = plan_instance_processes(&target).await.unwrap();
        let web_id = first.records.iter().find(|p| p.name == "web").unwrap().id;
        apply_instance_plan(&first, &json!([{"process_id": web_id, "state": "active"}]))
            .await
            .unwrap();
        let web = get(web_id).await.unwrap();
        assert_eq!(
            (web.status.as_str(), web.runtime_status.as_deref()),
            ("active", Some("active"))
        );
        // A changed and a moved definition: planning changes neither record, abandoning keeps them as they were.
        save("web", "/bin/false").await;
        db::projects::save_project_process(
            &definition(
                "queue",
                &["production"],
                json!({"runtime": "systemd", "command": ["/bin/true"]}),
            ),
            Utc::now(),
        )
        .await
        .unwrap();
        let second = plan_instance_processes(&target).await.unwrap();
        assert_eq!(second.records.len(), 1);
        assert_eq!(second.records[0].id, web_id);
        assert_eq!(second.records[0].spec["command"], json!(["/bin/false"]));
        assert_eq!(second.removing.len(), 1);
        let queue_id = second.removing[0].id;
        abandon_instance_plan(&second).await.unwrap();
        assert_eq!(
            get(web_id).await.unwrap().spec["command"],
            json!(["/bin/true"])
        );
        assert_eq!(get(queue_id).await.unwrap().status, "active");
        // Applying takes the new spec and removes the moved one.
        assert_eq!(
            apply_instance_plan(&second, &json!([])).await.unwrap(),
            ["queue".to_owned()]
        );
        assert_eq!(
            get(web_id).await.unwrap().spec["command"],
            json!(["/bin/false"])
        );
        assert!(get(queue_id).await.is_none());
        // A Process whose Project process was deleted goes with the next deploy; the Instance's own Process stays.
        save("queue", "/bin/true").await;
        let third = plan_instance_processes(&target).await.unwrap();
        apply_instance_plan(&third, &json!([])).await.unwrap();
        let queue_id = third.records.iter().find(|p| p.name == "queue").unwrap().id;
        let own = pdb::insert_process(
            &NewProcess {
                node: "n1".into(),
                instance_id: Some(9),
                project_process_id: None,
                name: "own".into(),
                runtime: "systemd".into(),
                spec: Map::from_iter([("command".to_owned(), json!(["/bin/true"]))]),
                desired_state: RUNNING.into(),
            },
            Utc::now(),
        )
        .await
        .unwrap();
        assert!(!own.project_copy);
        db::projects::delete_project_process("id-queue")
            .await
            .unwrap();
        assert!(get(queue_id).await.unwrap().project_copy);
        let ids = |all: &[Process]| all.iter().map(|p| p.id).collect::<Vec<_>>();
        let fourth = plan_instance_processes(&target).await.unwrap();
        assert_eq!(ids(&fourth.records), [web_id, own.id]);
        assert_eq!(ids(&fourth.removing), [queue_id]);
        // Created again, the Project process takes the copy's name and record over once the plan is applied.
        db::projects::save_project_process(
            &ProjectProcess {
                id: "id-queue-2".into(),
                ..definition(
                    "queue",
                    &["development"],
                    json!({"runtime": "systemd", "command": ["/bin/sleep", "1"]}),
                )
            },
            Utc::now(),
        )
        .await
        .unwrap();
        let fifth = plan_instance_processes(&target).await.unwrap();
        assert!(fifth.removing.is_empty());
        let queue = fifth.records.iter().find(|p| p.name == "queue").unwrap();
        assert_eq!(queue.id, queue_id);
        assert_eq!(get(queue_id).await.unwrap().project_process_id, None);
        assert_eq!(
            apply_instance_plan(&fifth, &json!([])).await.unwrap(),
            Vec::<String>::new()
        );
        let queue = get(queue_id).await.unwrap();
        assert_eq!(queue.project_process_id.as_deref(), Some("id-queue-2"));
        assert_eq!(queue.spec["command"], json!(["/bin/sleep", "1"]));
        assert!(get(own.id).await.is_some());
        // Shared record_result: Unchanged removes only creating rows and keeps existing ones; Installed applies specs
        // and deletes removing rows.
        save("ssr", "/bin/ssr").await;
        save("web", "/bin/updated").await;
        let sixth = plan_instance_processes(&target).await.unwrap();
        let ssr_id = sixth.records.iter().find(|p| p.name == "ssr").unwrap().id;
        assert_eq!(get(ssr_id).await.unwrap().status, "creating");
        assert!(
            record_result(&sixth, Outcome::Unchanged)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(get(ssr_id).await.is_none());
        assert_eq!(
            get(web_id).await.unwrap().spec["command"],
            json!(["/bin/false"])
        );
        let seventh = plan_instance_processes(&target).await.unwrap();
        let ssr_id = seventh.records.iter().find(|p| p.name == "ssr").unwrap().id;
        record_result(
            &seventh,
            Outcome::Installed(&json!([{"process_id": ssr_id, "state": "active"}])),
        )
        .await
        .unwrap();
        let ssr = get(ssr_id).await.unwrap();
        assert_eq!(
            (ssr.status.as_str(), ssr.runtime_status.as_deref()),
            ("active", Some("active"))
        );
        assert_eq!(
            get(web_id).await.unwrap().spec["command"],
            json!(["/bin/updated"])
        );
        // A failed create fails each planned Process.
        fail_instance_plan(&seventh).await.unwrap();
        assert_eq!(get(web_id).await.unwrap().status, "failed");
    }

    #[laravel::test(app = crate::app::testing)]
    async fn rename_reuse_and_swap_match_by_project_process_id(app: Application) {
        let _s = state(&app).await;
        db::insert_node("n1", "h", &[], Utc::now()).await.unwrap();
        crate::db::sql(
            "INSERT INTO projects (id, name, slug, code, type, source_access, created_at, updated_at)
             VALUES (1, 'A', 'a', 'AAA', 'generic', 'none', 't', 't');
             INSERT INTO instances (id, project_id, node, name, status, created_at, updated_at)
             VALUES (9, 1, 'n1', 'default', 'active', 't', 't');",
        )
        .unwrap()
        .unprepared()
        .await
        .unwrap();
        let save_def = |id: &str, name: &str, cmd: &str| {
            let def = ProjectProcess {
                id: id.into(),
                project_id: 1,
                name: name.into(),
                environments: vec!["development".into()],
                spec: json!({"runtime": "systemd", "command": [cmd]})
                    .as_object()
                    .unwrap()
                    .clone(),
            };
            async move {
                db::projects::save_project_process(&def, Utc::now())
                    .await
                    .unwrap()
            }
        };
        let target = InstanceTarget {
            instance_id: 9,
            node: "n1".into(),
            project_id: 1,
            role: InstanceRole::Default,
            application: "/srv/workspace".into(),
            route_domain: None,
            route_domains: Vec::new(),
            clone_source: None,
            for_create: false,
        };

        // Deploy initial `worker` (uuid-1).
        save_def("uuid-1", "worker", "/bin/worker-v1").await;
        let p0 = plan_instance_processes(&target).await.unwrap();
        apply_instance_plan(&p0, &json!([])).await.unwrap();
        let worker_id = p0.records[0].id;

        // Rename uuid-1 to `worker-legacy` and create a brand-new `worker` (uuid-2).
        save_def("uuid-1", "worker-legacy", "/bin/worker-v1").await;
        save_def("uuid-2", "worker", "/bin/worker-v2").await;
        let p1 = plan_instance_processes(&target).await.unwrap();
        assert!(p1.removing.is_empty());
        let legacy = p1
            .records
            .iter()
            .find(|p| p.project_process_id.as_deref() == Some("uuid-1"))
            .expect("uuid-1 planned");
        let fresh = p1
            .records
            .iter()
            .find(|p| p.project_process_id.as_deref() == Some("uuid-2"))
            .expect("uuid-2 planned");
        assert_eq!(legacy.id, worker_id);
        assert_eq!(legacy.name, "worker-legacy");
        assert_ne!(fresh.id, worker_id);
        assert_eq!(fresh.name, "worker");
        // Abandoning removes only the new creating row and keeps Process `worker_id` named `worker`.
        abandon_instance_plan(&p1).await.unwrap();
        assert_eq!(
            pdb::get_process(worker_id).await.unwrap().unwrap().name,
            "worker"
        );
        assert!(pdb::get_process(fresh.id).await.unwrap().is_none());

        // Re-plan and apply: both names land cleanly.
        let p2 = plan_instance_processes(&target).await.unwrap();
        apply_instance_plan(&p2, &json!([])).await.unwrap();
        let legacy_db = pdb::get_process(worker_id).await.unwrap().unwrap();
        assert_eq!(legacy_db.name, "worker-legacy");
        assert_eq!(legacy_db.project_process_id.as_deref(), Some("uuid-1"));
        let fresh_id = p2
            .records
            .iter()
            .find(|p| p.project_process_id.as_deref() == Some("uuid-2"))
            .unwrap()
            .id;
        let fresh_db = pdb::get_process(fresh_id).await.unwrap().unwrap();
        assert_eq!(fresh_db.name, "worker");
        assert_eq!(fresh_db.status, "active");

        // Swap the two names: uuid-1 -> `worker`, uuid-2 -> `worker-legacy`.
        // Update uuid-1 to a temporary name first to satisfy project_processes unique (project_id, name).
        save_def("uuid-1", "worker-tmp", "/bin/worker-v1").await;
        save_def("uuid-2", "worker-legacy", "/bin/worker-v2").await;
        save_def("uuid-1", "worker", "/bin/worker-v1").await;
        let p3 = plan_instance_processes(&target).await.unwrap();
        assert!(p3.removing.is_empty());
        // Abandoning keeps the previous DB names untouched.
        abandon_instance_plan(&p3).await.unwrap();
        assert_eq!(
            pdb::get_process(worker_id).await.unwrap().unwrap().name,
            "worker-legacy"
        );
        assert_eq!(
            pdb::get_process(fresh_id).await.unwrap().unwrap().name,
            "worker"
        );
        // Applying swaps both names in one transaction without unique-index failure.
        let p4 = plan_instance_processes(&target).await.unwrap();
        apply_instance_plan(&p4, &json!([])).await.unwrap();
        assert_eq!(
            pdb::get_process(worker_id).await.unwrap().unwrap().name,
            "worker"
        );
        assert_eq!(
            pdb::get_process(fresh_id).await.unwrap().unwrap().name,
            "worker-legacy"
        );
    }

    #[laravel::test(app = crate::app::testing)]
    async fn a_planning_conflict_leaks_no_creating_rows(app: Application) {
        let _s = state(&app).await;
        db::insert_node("n1", "h", &[], Utc::now()).await.unwrap();
        crate::db::sql(
            "INSERT INTO projects (id, name, slug, code, type, source_access, created_at, updated_at)
             VALUES (1, 'A', 'a', 'AAA', 'generic', 'none', 't', 't');
             INSERT INTO instances (id, project_id, node, name, status, created_at, updated_at)
             VALUES (9, 1, 'n1', 'default', 'active', 't', 't');",
        )
        .unwrap()
        .unprepared()
        .await
        .unwrap();
        // Own Process named `zzz` on the Instance.
        let own = pdb::insert_process(
            &NewProcess {
                node: "n1".into(),
                instance_id: Some(9),
                project_process_id: None,
                name: "zzz".into(),
                runtime: "systemd".into(),
                spec: Map::from_iter([("command".to_owned(), json!(["/bin/true"]))]),
                desired_state: RUNNING.into(),
            },
            Utc::now(),
        )
        .await
        .unwrap();
        for name in ["aaa", "zzz"] {
            db::projects::save_project_process(
                &definition(
                    name,
                    &["development"],
                    json!({"runtime": "systemd", "command": ["/bin/true"]}),
                ),
                Utc::now(),
            )
            .await
            .unwrap();
        }
        let target = InstanceTarget {
            instance_id: 9,
            node: "n1".into(),
            project_id: 1,
            role: InstanceRole::Default,
            application: "/srv/workspace".into(),
            route_domain: None,
            route_domains: Vec::new(),
            clone_source: None,
            for_create: false,
        };
        let err = plan_instance_processes(&target).await.unwrap_err();
        assert!(err.starts_with("process.name_taken"), "{err}");
        // Planning must be all-or-nothing: `aaa` was not left behind as a `creating` row.
        let remaining = pdb::list_processes(&Owner::Instance(9), None, 100)
            .await
            .unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, own.id);
    }

    #[laravel::test(app = crate::app::testing)]
    async fn fail_instance_plan_handles_rename_and_reuse_on_failed_create_retry(app: Application) {
        let _s = state(&app).await;
        db::insert_node("n1", "h", &[], Utc::now()).await.unwrap();
        crate::db::sql(
            "INSERT INTO projects (id, name, slug, code, type, source_access, created_at, updated_at)
             VALUES (1, 'A', 'a', 'AAA', 'generic', 'none', 't', 't');
             INSERT INTO instances (id, project_id, node, name, status, created_at, updated_at)
             VALUES (9, 1, 'n1', 'default', 'failed', 't', 't');",
        )
        .unwrap()
        .unprepared()
        .await
        .unwrap();
        let save_def = |id: &str, name: &str, cmd: &str| {
            let def = ProjectProcess {
                id: id.into(),
                project_id: 1,
                name: name.into(),
                environments: vec!["development".into()],
                spec: json!({"runtime": "systemd", "command": [cmd]})
                    .as_object()
                    .unwrap()
                    .clone(),
            };
            async move {
                db::projects::save_project_process(&def, Utc::now())
                    .await
                    .unwrap()
            }
        };
        let target = InstanceTarget {
            instance_id: 9,
            node: "n1".into(),
            project_id: 1,
            role: InstanceRole::Default,
            application: "/srv/workspace".into(),
            route_domain: None,
            route_domains: Vec::new(),
            clone_source: None,
            for_create: false,
        };

        // First create fails: leaves uuid-1 ("worker") in `failed`.
        save_def("uuid-1", "worker", "/bin/worker-v1").await;
        let first = plan_instance_processes(&target).await.unwrap();
        fail_instance_plan(&first).await.unwrap();
        let legacy_id = first.records[0].id;
        assert_eq!(
            pdb::get_process(legacy_id).await.unwrap().unwrap().status,
            "failed"
        );

        // Rename uuid-1 to `worker-legacy` and add uuid-2 named `worker`.
        save_def("uuid-1", "worker-legacy", "/bin/worker-v1").await;
        save_def("uuid-2", "worker", "/bin/worker-v2").await;
        let retry = plan_instance_processes(&target).await.unwrap();
        let fresh_id = retry
            .records
            .iter()
            .find(|p| p.project_process_id.as_deref() == Some("uuid-2"))
            .expect("uuid-2 planned")
            .id;

        // Failing the retry must apply the rename and fail both rows without hitting UNIQUE(instance_id, name).
        fail_instance_plan(&retry).await.unwrap();
        let legacy_db = pdb::get_process(legacy_id).await.unwrap().unwrap();
        let fresh_db = pdb::get_process(fresh_id).await.unwrap().unwrap();
        assert_eq!(
            (legacy_db.name.as_str(), legacy_db.status.as_str()),
            ("worker-legacy", "failed")
        );
        assert_eq!(
            (fresh_db.name.as_str(), fresh_db.status.as_str()),
            ("worker", "failed")
        );
        // Subsequent startup cleanup must succeed cleanly.
        pdb::fail_unfinished(Utc::now()).await.unwrap();
    }

    #[test]
    fn plan_refuses_two_dev_servers_or_port_5173_collision() {
        let vp = definition(
            "vp-dev",
            &["development"],
            json!({
                "runtime": "systemd",
                "preset": "vp-dev",
                "preset_version": 1,
                "command": presets::definition_command("vp-dev").unwrap(),
            }),
        );
        let vite = definition(
            "vite",
            &["development"],
            json!({
                "runtime": "systemd",
                "preset": "vite",
                "preset_version": 1,
                "command": presets::definition_command("vite").unwrap(),
            }),
        );
        // Copy cannot run both `vite` and `vp-dev`.
        let err = plan(
            &[vite.clone(), vp.clone()],
            InstanceRole::Copy,
            "/srv/workspace",
        )
        .unwrap_err();
        assert!(err.starts_with("process.container_port_conflict"), "{err}");

        // Default skips `vite`, so `vp-dev` + normal worker succeeds (projected ORBIT_DEV_SERVER_PORT
        // must not trigger a false port conflict).
        let worker = definition(
            "queue",
            &["development"],
            json!({"runtime": "systemd", "command": ["php", "artisan", "queue:work"]}),
        );
        let ok = plan(
            &[vp.clone(), worker],
            InstanceRole::Default,
            "/srv/workspace",
        )
        .unwrap();
        assert_eq!(ok.len(), 2);

        // Another Project process binding port 5173 by env or flag is refused.
        for colliding in [
            json!({"runtime": "systemd", "command": ["node", "srv.js", "--port=5173"]}),
            json!({"runtime": "systemd", "command": ["node", "srv.js", "--port", "5173"]}),
            json!({"runtime": "systemd", "command": ["node", "srv.js"], "environment": {"PORT": "5173"}}),
        ] {
            let other = definition("custom", &["development"], colliding.clone());
            let err = plan(
                &[vp.clone(), other],
                InstanceRole::Default,
                "/srv/workspace",
            )
            .unwrap_err();
            assert!(
                err.starts_with("process.container_port_conflict"),
                "{colliding}: {err}"
            );
        }
        // A reserved ORBIT_DEV_SERVER_PORT binds nothing: the unit renders Orbit's own value.
        let reserved = definition(
            "custom",
            &["development"],
            json!({"runtime": "systemd", "command": ["node", "srv.js"],
                   "environment": {"ORBIT_DEV_SERVER_PORT": "5173", "QUEUE": "default"}}),
        );
        let planned = plan(
            &[vp.clone(), reserved],
            InstanceRole::Default,
            "/srv/workspace",
        )
        .unwrap();
        assert_eq!(
            planned[1].spec["environment"],
            json!({"QUEUE": "default"}),
            "the stored spec keeps no reserved key"
        );
    }

    #[laravel::test(app = crate::app::testing)]
    async fn plan_instance_processes_refuses_own_process_port_5173_without_leaking(
        app: Application,
    ) {
        let _s = state(&app).await;
        db::insert_node("n1", "h", &[], Utc::now()).await.unwrap();
        crate::db::sql(
            "INSERT INTO projects (id, name, slug, code, type, source_access, created_at, updated_at)
             VALUES (1, 'A', 'a', 'AAA', 'generic', 'none', 't', 't');
             INSERT INTO instances (id, project_id, node, name, status, created_at, updated_at)
             VALUES (9, 1, 'n1', 'default', 'active', 't', 't');",
        )
        .unwrap()
        .unprepared()
        .await
        .unwrap();
        let own = pdb::insert_process(
            &NewProcess {
                node: "n1".into(),
                instance_id: Some(9),
                project_process_id: None,
                name: "custom-dev".into(),
                runtime: "systemd".into(),
                spec: json!({"command": ["/usr/bin/node", "dev.js", "--port=5173"]})
                    .as_object()
                    .unwrap()
                    .clone(),
                desired_state: RUNNING.into(),
            },
            Utc::now(),
        )
        .await
        .unwrap();
        db::projects::save_project_process(
            &definition(
                "vp-dev",
                &["development"],
                json!({
                    "runtime": "systemd",
                    "preset": "vp-dev",
                    "preset_version": 1,
                    "command": presets::definition_command("vp-dev").unwrap(),
                }),
            ),
            Utc::now(),
        )
        .await
        .unwrap();
        let target = InstanceTarget {
            instance_id: 9,
            node: "n1".into(),
            project_id: 1,
            role: InstanceRole::Default,
            application: "/srv/workspace".into(),
            route_domain: Some("a.orbit".into()),
            route_domains: vec!["a.orbit".into()],
            clone_source: None,
            for_create: false,
        };
        let err = plan_instance_processes(&target).await.unwrap_err();
        assert!(err.starts_with("process.container_port_conflict"), "{err}");
        let remaining = pdb::list_processes(&Owner::Instance(9), None, 100)
            .await
            .unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, own.id);
    }
}
