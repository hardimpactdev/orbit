//! A production Instance's release containers (Orbit's ADR 0263, hot, live and old), in the node's `<prefix>-releases`
//! project:
//!
//! | Container | Name | Role |
//! | --- | --- | --- |
//! | Preparation | `prepare-instance-<id>` | Builds each release off traffic, then stops |
//! | Candidate | `instance-<id>-<sha12>` | Clone of the sealed build, checked privately |
//! | Live | `instance-<id>-<sha12>` | Serves, autostarts, runs the Processes |
//! | Old | `instance-<id>-<sha12>` | The previous live, stopped, kept for rollback |
//!
//! Every container mounts the Instance's custom volume `instance-<id>-shared` at `/srv/shared`. The node keeps
//! `/var/lib/<prefix>/production/<id>/`: `live` (link to the serving container) and `.release/` (`inventory.json`,
//! `operation.json` and one record per release that served). The node's Caddy keeps the live release's address as the
//! Instance's upstream ([`orbit_caddy::Caddy::switch_release`]); a switch patches each of the Instance's sites through
//! Caddy's admin socket.
//!
//! - `instance.create` (`"flavor": "production"`): the volume and the Instance's folder. Its Routes answer 503 until the
//!   first release.
//! - `instance.deploy` and `instance.rollback`: one release, phase by phase ([`flow`]).
//! - `instance.release_read`: what serves, checked against the link and Caddy's upstream.
//! - `instance.capacity_read`: the figures the Hub's capacity check needs.
//! - `instance.destroy` (`"flavor": "production"`): every release container, the volume and the node's files.
//! - `instance.transfer_export`, `instance.transfer_import` and `instance.transfer_restore` (`"flavor": "production"`):
//!   the live release, the volume and the release state move to another node, or serve again on this one ([`transfer`]).

mod flow;
mod node;
pub(in crate::executor) mod split;
mod stability;
mod transfer;

use orbit_proto::ActionError;
use orbit_proto::production::ReleaseRole;

use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use super::super::Context;
use super::phases::Step;
use super::render::Web;
use super::{in_workspace, parse, valid_branch};
pub use node::{Lock, SHARED, capacity_read};
use node::{Node, Paths};
pub use split::{split_web_deploy, split_worker_cutover, split_worker_prepare};
pub(super) use transfer::{
    MANIFEST_LIMIT, Manifest, Part, RestoreParams as TransferRestoreParams,
    StageParams as TransferStageParams, discard as transfer_discard, drain_live as transfer_drain,
    present as transfer_present, release_container as transfer_container,
    release_project as transfer_project, restore_live as transfer_restore, stage as transfer_stage,
};

/// Params of a production `instance.deploy` or `instance.rollback`. The `.env` content is a secret: it never reaches a
/// log, a progress report, an error or the journal.
#[derive(Debug, Deserialize)]
pub struct ReleaseParams {
    flavor: String,
    pub instance_id: u64,
    pub instance_name: String,
    /// The Hub's Operation id: names the seal and the journal.
    pub operation: String,
    pub commit: String,
    #[serde(default)]
    pub expected_live: Option<String>,
    pub repository_url: String,
    /// The GitHub App's read token the node fetches with; none for a repository the App does not cover. A secret.
    #[serde(default)]
    pub source_token: Option<String>,
    pub branch: String,
    /// The Route domains the release answers for, with their publication.
    pub routes: Vec<RouteSpec>,
    /// The production readiness path.
    pub health_path: String,
    pub application: String,
    pub web: Web,
    /// Workspace paths that live on the shared volume (Orbit's default: the application's `storage`).
    #[serde(default)]
    pub shared_paths: Vec<String>,
    /// The `.env` the Hub rendered. A secret.
    pub environment: String,
    #[serde(default)]
    pub steps: Vec<Step>,
    /// `after_activation` steps, run in the new live after the public check.
    #[serde(default)]
    pub after_steps: Vec<Step>,
    /// Each Process as `process.create` takes it; `start` names whether the release runs it.
    #[serde(default)]
    pub processes: Vec<Value>,
    /// Each Schedule as `schedule.install_instance_definitions` takes it; `desired` names whether the live release
    /// runs its timer.
    #[serde(default)]
    pub schedules: Vec<orbit_proto::ScheduleDefinition>,
    /// What the Instance's attachments need each release container to reach, as `instance.connection_environment`
    /// takes it.
    pub access: super::attach::Access,
    /// The PHP and Bun minors the release runs with; none runs the default PHP minor and no Bun. The preparation
    /// container records them, so the release cloned from it keeps them through a rollback.
    #[serde(default)]
    pub runtime: Option<crate::executor::roles::instances::Selection>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RouteSpec {
    pub domain: String,
    pub publication: String,
}

fn is_commit(c: &str) -> bool {
    c.len() == 40 && c.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// A path below the workspace, relative, without `..`, `.` or a control character.
fn valid_shared(p: &str) -> bool {
    (1..=255).contains(&p.len())
        && !p.starts_with('/')
        && !p
            .split('/')
            .any(|s| s.is_empty() || s == "." || s == ".." || s.starts_with('.'))
        && p.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-./".contains(&b))
}

fn check(p: &mut ReleaseParams) -> Result<(), String> {
    use orbit_proto::step_limits::{MAX_SETUP_INPUT_BYTES, MAX_SETUP_INPUTS, normalize_input};
    if p.flavor != "production" {
        return Err("params.flavor must be production".into());
    }
    if !is_commit(&p.commit) || p.expected_live.as_deref().is_some_and(|c| !is_commit(c)) {
        return Err("params.commit and params.expected_live must be full commit ids".into());
    }
    if !valid_branch(&p.branch) {
        return Err("params.branch is not a branch name".into());
    }
    if !p.repository_url.starts_with("https://") || p.repository_url.contains(['\n', '\0', ' ']) {
        return Err("params.repository_url must be an https URL".into());
    }
    if !in_workspace(&p.application)
        || !p.web.root.as_deref().is_some_and(in_workspace)
        || !in_workspace(&p.web.application)
    {
        return Err("params.application and params.web must be inside the workspace".into());
    }
    if p.health_path != orbit_proto::production::HEALTH_PATH {
        return Err("params.health_path must be /up".into());
    }
    if p.routes.is_empty()
        || p.routes.iter().any(|r| {
            !orbit_caddy::site::valid_domain(&r.domain)
                || !matches!(r.publication.as_str(), "private" | "public")
        })
    {
        return Err("params.routes must name at least one domain, private or public".into());
    }
    if p.shared_paths.iter().any(|s| !valid_shared(s)) {
        return Err("params.shared_paths must be workspace paths".into());
    }
    if p.steps.len() + p.after_steps.len() > 32
        || p.operation.is_empty()
        || !p
            .operation
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        return Err("params.steps or params.operation is not valid".into());
    }
    for step in &mut p.steps {
        if !super::machine::valid_step_name(&step.name) {
            return Err(format!("step {}: step name is not valid", step.name));
        }
        if step.inputs.len() > MAX_SETUP_INPUTS {
            return Err(format!(
                "step {}: inputs must be at most {MAX_SETUP_INPUTS} distinct workspace paths",
                step.name
            ));
        }
        for i in 0..step.inputs.len() {
            let path =
                normalize_input(&step.inputs[i], MAX_SETUP_INPUT_BYTES).ok_or_else(|| {
                    format!(
                        "step {}: inputs must be workspace paths without . or ..",
                        step.name
                    )
                })?;
            if step.inputs[..i].iter().any(|prior| prior == path) {
                return Err(format!("step {}: duplicate input {path}", step.name));
            }
            let len = path.len();
            step.inputs[i].truncate(len);
        }
    }
    for step in &p.after_steps {
        if !super::machine::valid_step_name(&step.name) {
            return Err(format!("step {}: step name is not valid", step.name));
        }
    }
    if p.after_steps.iter().any(|s| !s.inputs.is_empty()) {
        return Err("params.after_steps cannot declare inputs".into());
    }
    Ok(())
}

/// The plan's digest: every admitted value, so a retry with other input is refused. Only its hash is kept.
///
/// The source token is left out: a resumed Operation mints a fresh one for the same plan, which must not be refused.
fn digest(params: &Value) -> String {
    let mut plan = params.clone();
    if let Some(p) = plan.as_object_mut() {
        p.remove("source_token");
    }
    format!("{:x}", Sha256::digest(plan.to_string().as_bytes()))
}

fn release(ctx: &Context, params: &Value, action: flow::Action) -> Result<Value, ActionError> {
    let mut p: ReleaseParams = parse(params)?;
    check(&mut p)?;
    let plan = flow::Plan {
        operation: p.operation.clone(),
        action,
        sha: p.commit.clone(),
        expected_live: p.expected_live.clone(),
        steps: p.steps.clone(),
        after_steps: p.after_steps.clone(),
        digest: digest(params),
    };
    let mut node = Node::new(ctx, p.instance_id, Some(&p))?;
    let _lock = node.lock()?;
    let mut out = flow::run(&mut node, &plan)?;
    // The release checked every running unit active before it was verified.
    out["started"] = p
        .processes
        .iter()
        .filter(|s| s["start"].as_bool() == Some(true))
        .map(|s| json!({"process_id": s["process_id"], "state": "active"}))
        .collect();
    Ok(out)
}

/// `instance.deploy` of a production Instance: a new release from preparation, switched in once it is ready.
pub fn deploy(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    release(ctx, params, flow::Action::Deploy)
}

/// `instance.rollback`: the retained `old` serves again; the rolled-away live becomes `old`.
pub fn rollback(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    release(ctx, params, flow::Action::Rollback)
}

#[derive(Debug, Deserialize)]
struct InstanceParams {
    #[serde(default)]
    flavor: Option<String>,
    #[serde(default)]
    role: ReleaseRole,
    instance_id: u64,
}

/// A production Instance's live release container, held live by the release lock while the caller changes it.
pub struct Live {
    _lock: Lock,
    pub project: String,
    pub name: String,
}

impl Live {
    /// Keeps the selected release locked for the caller's action.
    pub(in crate::executor) fn new(lock: Lock, project: String, name: String) -> Self {
        Self {
            _lock: lock,
            project,
            name,
        }
    }
}

/// The live release container of production Instance `id`, or `None` when no release serves yet. Reads only until
/// the Instance's release folder exists.
pub fn live(ctx: &Context, id: u64) -> Result<Option<Live>, ActionError> {
    if !Paths::new(&ctx.roles, id).private.is_dir() {
        return Ok(None);
    }
    let mut node = Node::new(ctx, id, None)?;
    let lock = node.lock()?;
    Ok(node
        .live_container()?
        .map(|(project, name)| Live::new(lock, project, name)))
}

/// The releases project and the container the live link of production Instance `id` names, without the release lock:
/// a reader that only looks at the release. `None` when no release serves yet.
pub fn live_name(ctx: &Context, id: u64) -> Result<Option<(String, String)>, ActionError> {
    if !Paths::new(&ctx.roles, id).private.is_dir() {
        return Ok(None);
    }
    Node::new(ctx, id, None)?.live_container()
}

/// `instance.release_read`: Orbit's readback. Answers `{live, old, address, artifact}` (or
/// `{live, old, artifact, exposed_services, old_exposed_services}` when `role` is `worker`).
pub fn release_read(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let p: InstanceParams = parse(params)?;
    let mut node = Node::new(ctx, p.instance_id, None)?;
    let _lock = node.lock()?;
    if p.role == ReleaseRole::Worker {
        flow::worker_readback(&mut node)
    } else {
        flow::readback(&mut node)
    }
}

#[derive(Debug, Deserialize)]
struct EnvironmentParams {
    flavor: String,
    #[serde(default)]
    role: ReleaseRole,
    instance_id: u64,
    application: String,
    /// The `.env` the Hub rendered. A secret.
    environment: String,
    /// The Processes to restart when they run, `{process_id, name}`.
    #[serde(default)]
    restart: Vec<ProcessRef>,
}

#[derive(Debug, Deserialize)]
struct ProcessRef {
    process_id: u64,
    name: String,
}

/// `instance.release_environment`: Orbit's production `env:sync`. The live release gets the Hub's `.env`, its
/// configuration cache again when it has one, a web server reload and the restart of its running Processes in
/// `restart`. Answers `{live, runtime, restarted}`.
pub fn release_environment(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let p: EnvironmentParams = parse(params)?;
    if p.flavor != "production" {
        return Err("params.flavor must be production".into());
    }
    if !in_workspace(&p.application) {
        return Err("params.application must be inside the workspace".into());
    }
    let units = p
        .restart
        .iter()
        .map(|r| {
            crate::executor::processes::unit::unit_name(&ctx.roles.prefix, r.process_id, &r.name)
        })
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("params.restart: {e}"))?;
    let mut node = Node::new(ctx, p.instance_id, None)?;
    let lock = node.lock()?;
    node.sync_environment(lock, &p.application, &p.environment, &units, p.role)
}

/// `instance.create` of a production Instance: the shared volume and the Instance's folder. A repeat changes nothing.
/// Its sites answer 503 until the first release switches them.
pub fn create(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let p: InstanceParams = parse(params)?;
    let paths = Paths::new(&ctx.roles, p.instance_id);
    let volume = node::ensure_volume(&ctx.roles, p.instance_id)?;
    let folder = paths.ensure()?;
    Ok(json!({"volume": volume, "folder": folder}))
}

/// `instance.destroy` of a production Instance: its containers, volume, mirror and node files.
pub fn destroy(
    ctx: &Context,
    params: &Value,
    phases: &orbit_proto::phases::Phases,
) -> Result<Value, ActionError> {
    let p: InstanceParams = parse(params)?;
    if p.flavor.as_deref() != Some("production") {
        return Err("params.flavor must be production".into());
    }
    let removed = phases.run("releases", || node::destroy(&ctx.roles, p.instance_id))?;
    // A transfer's import claim or receipt goes with the Instance.
    super::transfer::forget_import_state(&ctx.roles.state, p.instance_id);
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params() -> Value {
        json!({
            "flavor": "production", "instance_id": 4, "instance_name": "production", "operation": "0b9e-11",
            "commit": "a".repeat(40), "expected_live": null, "repository_url": "https://git.test/shop.git",
            "branch": "main", "routes": [{"domain": "shop.orbit", "publication": "private"}], "health_path": "/up",
            "application": "/srv/workspace", "web": {"root": "/srv/workspace/public", "application": "/srv/workspace"},
            "shared_paths": ["storage"], "environment": "APP_KEY=x\n", "steps": [], "processes": [],
            "access": {},
        })
    }

    #[test]
    fn a_fresh_source_token_keeps_the_plan_digest() {
        let plain = digest(&params());
        let mut first = params();
        first["source_token"] = json!("ghs_first");
        let mut resumed = params();
        resumed["source_token"] = json!("ghs_resumed");
        assert_eq!(digest(&first), plain);
        assert_eq!(digest(&resumed), plain);
        let mut other = params();
        other["branch"] = json!("next");
        assert_ne!(digest(&other), plain);
    }

    #[test]
    fn params_are_checked_before_anything_runs() {
        let mut ok: ReleaseParams = parse(&params()).unwrap();
        check(&mut ok).unwrap();
        // Every release container gets the attachments' access, so the plan always names it.
        let mut without = params();
        without.as_object_mut().unwrap().remove("access");
        assert!(parse::<ReleaseParams>(&without).is_err());
        for (key, bad) in [
            ("commit", json!("abc")),
            ("branch", json!("-x")),
            ("repository_url", json!("ssh://git.test/x")),
            ("application", json!("/etc")),
            ("health_path", json!("/")),
            ("routes", json!([])),
            (
                "routes",
                json!([{"domain": "shop.orbit", "publication": "open"}]),
            ),
            ("shared_paths", json!(["../etc"])),
            ("shared_paths", json!([".env"])),
            ("operation", json!("a b")),
            ("flavor", json!("development")),
            (
                "steps",
                json!([{"name": "s", "command": "true", "timeout_seconds": 30, "inputs": ["../x"]}]),
            ),
            (
                "steps",
                json!([{"name": "../escape", "command": "true", "timeout_seconds": 30}]),
            ),
            (
                "after_steps",
                json!([{"name": "../escape", "command": "true", "timeout_seconds": 30}]),
            ),
            (
                "after_steps",
                json!([{"name": "s", "command": "true", "timeout_seconds": 30, "inputs": ["composer.lock"]}]),
            ),
        ] {
            let mut p = params();
            p[key] = bad;
            let mut parsed: ReleaseParams = parse(&p).unwrap();
            assert!(check(&mut parsed).is_err(), "{key}");
        }
        let mut p = params();
        p["extra"] = json!(1);
        assert!(parse::<ReleaseParams>(&p).is_ok());
    }

    #[test]
    fn the_plan_digest_follows_every_value() {
        let mut other = params();
        other["environment"] = json!("APP_KEY=y\n");
        assert_ne!(digest(&params()), digest(&other));
        assert_eq!(digest(&params()), digest(&params()));
    }
}
