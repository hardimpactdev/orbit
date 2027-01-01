//! `process.*`: a Process's systemd unit on this node or in one of its Instance containers.
//!
//! Each action is whole: `process.create` renders the unit, writes its environment file,
//! stages and verifies a candidate, publishes it and sets the desired state. The environment
//! file is named by its content's digest and the unit names that file, so a failed change
//! brings back the previous unit with its own environment; the previous file goes only once
//! the new unit is active. Every call acts
//! only on a unit that carries the Process's marker (see [`unit`]).
//!
//! A call with `instance_id` acts in that Instance's container through Incus ([`container`]),
//! with the same unit lifecycle, rendering and root-only environment file as on the node. The
//! unit runs as the app account with the container's `PATH` (Orbit's `ContainerProcesses`).
//! `process.install_instance_definitions` installs a new Instance's Processes and removes every
//! other Process unit its container holds, such as the ones a copy brings from its seed.
//!
//! A call with `"flavor": "production"` acts in the production Instance's live release container,
//! under its release lock, with the production runtime's `PATH`. Each release installs the
//! Instance's Processes ([`install_release_definitions`]) and the release switch moves the running
//! ones to the release that serves, as Orbit's handover does.

pub mod check;
pub mod container;
pub mod docker;
pub(crate) mod egress;
pub mod journal;
pub mod render;
pub mod unit;

use orbit_proto::ActionError;

use std::{
    collections::BTreeMap,
    path::Path,
    sync::{Mutex, PoisonError},
};

use serde::Deserialize;
use serde_json::{Value, json};

use orbit_proto::rpc::{ProcessLogs, ProcessLogsReply, ProcessRuntime};

use super::Context;
use super::instance::{self, incus, render::APP_HOME, render::APP_USER};
use super::roles::instances;
use container::Container;
use render::{DEFAULT_RESTART_POLICY, Placement, Spec};
use unit::{
    Control, Desired, Files, Local, Node, Output, ProcessError, Programs, System, converge_failed,
    invalid, logs_failed, marked, unit_name,
};

/// Where systemd reads units the agent writes, on the node and in a container.
pub const UNITS: &str = "/etc/systemd/system";

/// The most lines and bytes one `process.logs` read returns.
pub const MAX_LOG_LINES: u32 = 1000;
pub const MAX_LOG_BYTES: usize = 1024 * 1024;

/// The same folders on the node and in a container: units, candidates under `/etc/<prefix>`.
fn node_with<P, F>(ctx: &Context, programs: P, files: F) -> Node<P, F> {
    Node {
        prefix: ctx.roles.prefix.clone(),
        units: UNITS.into(),
        candidates: format!("{}/systemd-candidates", ctx.roles.etc()).into(),
        programs,
        files,
    }
}

/// Checks that an Instance's container exists and is running; missing containers report
/// `process.target_unavailable` and frozen or stopped containers report `process.target_inactive`.
fn check_container_running(status: Option<&str>) -> Result<(), ProcessError> {
    match status {
        None => Err(ProcessError::TargetUnavailable {}),
        Some("Running") => Ok(()),
        Some(other) => Err(ProcessError::TargetInactive {
            status: other.to_owned(),
        }),
    }
}

/// The Instance's container, which must exist and be running.
fn in_container(
    ctx: &Context,
    instance_id: u64,
) -> Result<Node<Container, Container>, ActionError> {
    let project = instance::project_of(&ctx.roles, instance_id)?;
    let name = instance::container_name(instance_id);
    let found = incus::instance(&project, &name)?;
    check_container_running(found.as_ref().map(|p| p.status.as_str()))
        .map_err(ActionError::from)?;
    let c = Container::new(project, name);
    Ok(node_with(ctx, c.clone(), c))
}

/// The production Instance's live release container, woken if asleep and held under its release
/// lock while the returned guard lives.
fn in_release(
    ctx: &Context,
    instance_id: u64,
) -> Result<(Node<Container, Container>, instance::Live), ActionError> {
    let live = instance::live(ctx, instance_id)?.ok_or(ProcessError::TargetUnavailable {})?;
    in_release_with(
        ctx,
        instance_id,
        live,
        instance::ensure_live_awake,
        |container| Ok(incus::instance(&container.project, &container.name)?.map(|p| p.status)),
    )
}

fn in_release_with(
    ctx: &Context,
    instance_id: u64,
    live: instance::Live,
    wake: impl FnOnce(&Context, u64, &instance::Live) -> Result<(), String>,
    status: impl FnOnce(&Container) -> Result<Option<String>, ActionError>,
) -> Result<(Node<Container, Container>, instance::Live), ActionError> {
    wake(ctx, instance_id, &live)?;
    let c = Container::new(live.project.clone(), live.name.clone());
    check_container_running(status(&c)?.as_deref()).map_err(ActionError::from)?;
    Ok((node_with(ctx, c.clone(), c), live))
}

/// Where a `process.*` call acts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Where {
    Node,
    Instance(u64),
    Release(u64),
}

impl Where {
    fn of(instance_id: Option<u64>, production: bool) -> Result<Self, ActionError> {
        match (instance_id, production) {
            (None, false) => Ok(Self::Node),
            (Some(id), false) => Ok(Self::Instance(id)),
            (Some(id), true) => Ok(Self::Release(id)),
            (None, true) => Err(invalid("a production Process names its instance_id").into()),
        }
    }
}

/// The params without `flavor`, and whether they name a production Instance.
fn production(params: &Value) -> Result<(bool, Value), ActionError> {
    let mut params = params.clone();
    match params.as_object_mut().and_then(|o| o.remove("flavor")) {
        None => Ok((false, params)),
        Some(f) if f == "production" => Ok((true, params)),
        Some(_) => Err(invalid("params.flavor must be production").into()),
    }
}

/// Runs `$body` with `$node` bound to the node itself, the Instance's container, or the
/// production Instance's live release.
macro_rules! on_target {
    ($ctx:expr, $where:expr, $node:ident => $body:expr) => {
        match $where {
            Where::Node => {
                let mut $node = node_with($ctx, System, Local);
                $body
            }
            Where::Instance(id) => {
                let mut $node = in_container($ctx, id)?;
                $body
            }
            Where::Release(id) => {
                let (mut $node, _live) = in_release($ctx, id)?;
                $body
            }
        }
    };
}

/// `/etc/<prefix>/processes`: a folder per Process of root-only environment files, each named
/// by its content's digest (`<id>/<sha256>.env`).
fn environment_dir(ctx: &Context) -> String {
    format!("{}/processes", ctx.roles.etc())
}

fn parse<T: serde::de::DeserializeOwned>(params: &Value) -> Result<T, ActionError> {
    T::deserialize(params)
        .map_err(|e| ActionError::coded("process.invalid", format_args!("invalid params: {e}")))
}

/// Names the Process: its id and name make its unit name. `instance_id` names the Instance whose
/// container holds it; without it the unit is on the node.
#[derive(Debug, Deserialize)]
pub struct Target {
    #[serde(default)]
    pub instance_id: Option<u64>,
    pub process_id: u64,
    pub name: String,
}

#[derive(Debug, Deserialize)]
pub struct CreateInput {
    #[serde(default)]
    pub instance_id: Option<u64>,
    pub process_id: u64,
    pub name: String,
    /// The account the unit runs as; the agent user when absent. An Instance's Process always
    /// runs as the app account and names none.
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default)]
    pub working_directory: Option<String>,
    pub command: Vec<String>,
    #[serde(default)]
    pub environment: BTreeMap<String, String>,
    /// A file systemd reads values from when it exists, such as the application's `.env`.
    #[serde(default)]
    pub environment_file: Option<String>,
    #[serde(default)]
    pub required_mount_paths: Vec<String>,
    #[serde(default)]
    pub restart_policy: Option<String>,
    /// Start (and enable) the unit; otherwise it is installed stopped and disabled.
    pub start: bool,
}

/// Params [`CreateInput`]. Installs the unit and sets its desired state; a repeat with the
/// same content changes nothing but the state.
pub fn create_action(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    if docker::is_docker(params) {
        let input: docker::DockerInput = parse(params)?;
        egress::prepare(&ctx.roles, &input)?;
        let dir = environment_dir(ctx);
        return docker::create(&docker::Docker, &docker_place(ctx, &dir), &input)
            .map_err(ActionError::from);
    }
    let (production, params) = production(params)?;
    let input: CreateInput = parse(&params)?;
    let at = Where::of(input.instance_id, production)?;
    let selection = selection_at(ctx, at)?;
    let placed = place(ctx, input, production, &selection)?;
    on_target!(ctx, at, node => create(&mut node, &environment_dir(ctx), placed.spec, placed.start)
        .map_err(ActionError::from))
}

/// Params [`docker::DockerInput`]. Changes a docker Process: a new image is pulled, the container replaced and checked,
/// and the previous container comes back when the check fails. A systemd Process has its version in its Tool or its
/// Instance's code, and changes its unit with `process.create`.
pub fn update_action(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    if !docker::is_docker(params) {
        return Err(invalid(
            "process.update changes a docker Process; a systemd Process follows its Tool or its Instance's code",
        ).into());
    }
    let input: docker::DockerInput = parse(params)?;
    egress::prepare(&ctx.roles, &input)?;
    let dir = environment_dir(ctx);
    docker::update(
        &docker::Docker,
        &docker_place(ctx, &dir),
        &input,
        &check::Clock::new(),
        check::Timing::DEFAULT,
    )
    .map_err(ActionError::from)
}

/// Where a docker Process's files live, and whether the node is app-dev, whose Processes start on demand.
fn docker_place<'a>(ctx: &'a Context, environment_dir: &'a str) -> docker::Place<'a> {
    docker::Place {
        prefix: &ctx.roles.prefix,
        environment_dir,
        on_demand: Path::new(&format!("{}/app-dev", ctx.roles.role_marks())).exists(),
    }
}

/// A create input placed on its system: the unit's spec and whether to start it.
struct Placed {
    spec: Spec,
    start: bool,
}

/// The PHP and Bun minors of the container a `process.*` call acts in; the node's own Processes run none.
fn selection_at(ctx: &Context, at: Where) -> Result<instances::Runtime, ActionError> {
    Ok(match at {
        Where::Node => instances::Runtime::Legacy,
        Where::Instance(id) => instance::runtime(
            &instance::project_of(&ctx.roles, id)?,
            &instance::container_name(id),
        )?,
        Where::Release(id) => {
            let live = instance::live(ctx, id)?.ok_or(ProcessError::TargetUnavailable {})?;
            instance::runtime(&live.project, &live.name)?
        }
    })
}

/// The spec of `input` where it runs. On the node the unit runs as the named account or the
/// agent user. In a container it runs as the app account with the `PATH` of the PHP and Bun minors the container runs
/// (`selection`), the same in development and production containers, and a bare program name resolves to that
/// selection's runtime folder builds (Orbit's `ContainerProcessCommands`). A development container's unit also reads
/// its `instance.env`.
fn place(
    ctx: &Context,
    input: CreateInput,
    production: bool,
    selection: &instances::Runtime,
) -> Result<Placed, ActionError> {
    let s = &ctx.roles;
    let instance_env = (input.instance_id.is_some() && !production)
        .then(|| crate::executor::instance::dev_env::path(&s.prefix));
    let (user, command, placement) = match input.instance_id {
        None => (
            input.user.unwrap_or_else(|| s.user().to_owned()),
            input.command,
            Placement::Node,
        ),
        Some(_) => {
            if input.user.is_some() {
                return Err(invalid("an Instance's Process runs as the app account").into());
            }
            (
                APP_USER.to_owned(),
                resolve_in(input.command, &instances::runtime_dirs(s, selection)),
                Placement::Container {
                    home: APP_HOME.into(),
                    path: instances::path_for(s, selection),
                },
            )
        }
    };
    Ok(Placed {
        start: input.start,
        spec: Spec {
            id: input.process_id,
            name: input.name,
            user,
            working_directory: input.working_directory,
            command,
            environment: input.environment,
            required_mount_paths: input.required_mount_paths,
            restart_policy: input
                .restart_policy
                .unwrap_or_else(|| DEFAULT_RESTART_POLICY.into()),
            environment_file: input.environment_file,
            instance_env,
            placement,
        },
    })
}

/// A bare program name resolves to the first of the container's runtime folder `dirs` ([`instances::runtime_dirs`])
/// that holds it: its PHP minor, its Bun minor, then the shared programs. Every Instance container mounts the node's
/// runtime folder at the same path. Any other name stays for systemd's search path.
fn resolve_in(mut command: Vec<String>, dirs: &[String]) -> Vec<String> {
    if let Some(first) = command.first_mut()
        && !first.contains('/')
        && let Some(found) = dirs
            .iter()
            .map(|dir| format!("{dir}/{first}"))
            .find(|c| Path::new(c).exists())
    {
        *first = found;
    }
    command
}

fn create<P: Programs, F: Files>(
    node: &mut Node<P, F>,
    environment_dir: &str,
    spec: Spec,
    start: bool,
) -> Result<Value, ProcessError> {
    let files = render::render(&spec, &node.prefix, environment_dir)?;
    node.programs.check_account(&spec.user)?;
    // The environment file is named by its content, so the unit that names it changes with it:
    // the previous unit keeps its own file until the new one is active, and a rollback brings
    // back both.
    let written = match &files.environment {
        Some((path, content)) => {
            write_environment_file(&mut node.files, environment_dir, spec.id, path, content)?
        }
        None => false,
    };
    let desired = if start {
        Desired::Running
    } else {
        Desired::Stopped
    };
    let converged = match P::converge(node, &spec, &files, desired) {
        Ok(done) => done,
        Err(error) => {
            if written && let Some((path, _)) = &files.environment {
                drop_unreferenced(node, &files.unit, path);
            }
            return Err(error);
        }
    };
    let keep = files.environment.as_ref().map(|(path, _)| path.as_str());
    let environment_left = prune_environment_files(
        &mut node.files,
        environment_dir,
        spec.id,
        keep,
        converge_failed,
    )
    .is_err();
    Ok(json!({
        "unit": files.unit,
        "changed": converged.changed,
        "state": converged.state,
        "backup_left": converged.backup_left,
        "environment_left": environment_left,
    }))
}

/// Writes the Process's root-only environment file at its content's path, unless it is there.
/// Answers whether this call wrote it.
pub(super) fn write_environment_file<F: Files>(
    files: &mut F,
    environment_dir: &str,
    id: u64,
    path: &str,
    content: &str,
) -> Result<bool, ProcessError> {
    let io_fail =
        |step: &str, error: std::io::Error| converge_failed(step.into(), Output::io(&error));
    let folder = render::environment_folder(environment_dir, id);
    for dir in [environment_dir, folder.as_str()] {
        files
            .make_dir(Path::new(dir), 0o700)
            .map_err(|e| io_fail("prepare-environment", e))?;
    }
    let current = files
        .read(Path::new(path))
        .map_err(|e| io_fail("inspect-environment", e))?;
    if current.as_deref() == Some(content) {
        return Ok(false);
    }
    files
        .write_root(Path::new(path), content, 0o600)
        .map_err(|e| io_fail("write-environment", e))?;
    Ok(true)
}

/// Removes the environment file a failed change wrote, unless the unit in place names it.
fn drop_unreferenced<P: Programs, F: Files>(node: &mut Node<P, F>, unit: &str, path: &str) {
    let units = node.units.clone();
    if let Ok(text) = node.files.read(&units.join(unit))
        && !text.is_some_and(|t| t.contains(path))
    {
        let _ = node.files.remove(Path::new(path));
    }
}

/// Removes the Process's environment files other than `keep`, and its folder when nothing is
/// kept. Only files named by a digest are the Process's; any other entry stays.
pub(super) fn prune_environment_files<F: Files>(
    files: &mut F,
    environment_dir: &str,
    id: u64,
    keep: Option<&str>,
    fail: unit::Fail,
) -> Result<(), ProcessError> {
    let io_fail = |step: &str, error: std::io::Error| fail(step.into(), Output::io(&error));
    let folder = render::environment_folder(environment_dir, id);
    let names = files
        .list(Path::new(&folder))
        .map_err(|e| io_fail("list-environment", e))?;
    for name in names {
        let path = format!("{folder}/{name}");
        if keep == Some(path.as_str()) || !digest_file(&name) {
            continue;
        }
        files
            .remove(Path::new(&path))
            .map_err(|e| io_fail("remove-environment", e))?;
    }
    if keep.is_none() {
        files
            .remove_dir(Path::new(&folder))
            .map_err(|e| io_fail("remove-environment", e))?;
    }
    Ok(())
}

/// Whether `name` is an environment file name: a SHA-256 hex digest and `.env`.
fn digest_file(name: &str) -> bool {
    name.strip_suffix(".env").is_some_and(|digest| {
        digest.len() == 64
            && digest
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

/// Params [`Target`], or [`docker::DockerTarget`] for a docker Process. Starts and enables the unit.
pub fn start_action(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    control_action(ctx, params, Control::Start)
}

/// Params [`Target`], or [`docker::DockerTarget`]. Stops and disables the unit; a container stops and stays.
pub fn stop_action(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    control_action(ctx, params, Control::Stop)
}

/// Params [`Target`], or [`docker::DockerTarget`]. Enables and restarts the unit or restarts the container.
pub fn restart_action(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    control_action(ctx, params, Control::Restart)
}

fn control_action(ctx: &Context, params: &Value, control: Control) -> Result<Value, ActionError> {
    if docker::is_docker(params) {
        let target: docker::DockerTarget = parse(params)?;
        return docker::control(&docker::Docker, &ctx.roles.prefix, &target, control)
            .map_err(ActionError::from);
    }
    let (production, params) = production(params)?;
    let target: Target = parse(&params)?;
    let at = Where::of(target.instance_id, production)?;
    on_target!(ctx, at, node => control_on(&mut node, &target, control).map_err(ActionError::from))
}

fn control_on<P: Programs, F: Files>(
    node: &mut Node<P, F>,
    target: &Target,
    control: Control,
) -> Result<Value, ProcessError> {
    let unit = unit_name(&node.prefix, target.process_id, &target.name)?;
    let state = P::control_unit(node, control, target.process_id, &unit)?;
    Ok(json!({"unit": unit, "state": state}))
}

/// Params [`Target`], or [`docker::DockerTarget`]. Stops, disables and deletes the unit and its environment file, or
/// removes the container (its volumes stay) and its environment file.
pub fn destroy_action(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    if docker::is_docker(params) {
        let target: docker::DockerTarget = parse(params)?;
        let dir = environment_dir(ctx);
        return docker::destroy(&docker::Docker, &docker_place(ctx, &dir), &target)
            .map_err(ActionError::from);
    }
    let (production, params) = production(params)?;
    let target: Target = parse(&params)?;
    let at = Where::of(target.instance_id, production)?;
    on_target!(ctx, at, node => destroy(&mut node, &environment_dir(ctx), &target).map_err(ActionError::from))
}

fn destroy<P: Programs, F: Files>(
    node: &mut Node<P, F>,
    environment_dir: &str,
    target: &Target,
) -> Result<Value, ProcessError> {
    let unit = unit_name(&node.prefix, target.process_id, &target.name)?;
    let removed = remove_with_environment(node, environment_dir, target.process_id, &unit)?;
    Ok(json!({"unit": unit, "removed": removed}))
}

/// Removes the Process's unit and its environment files; answers whether it had a unit.
fn remove_with_environment<P: Programs, F: Files>(
    node: &mut Node<P, F>,
    environment_dir: &str,
    process_id: u64,
    unit: &str,
) -> Result<bool, ProcessError> {
    let removed = unit::remove(node, process_id, unit)?;
    prune_environment_files(
        &mut node.files,
        environment_dir,
        process_id,
        None,
        converge_failed,
    )?;
    Ok(removed)
}

/// `process.logs` (a call, [`orbit_proto::rpc::ProcessLogs`]): the unit's newest `lines` journal entries, or a docker
/// Process's container log, newest first, at most [`MAX_LOG_BYTES`].
pub fn logs_call(ctx: &Context, call: &ProcessLogs) -> Result<ProcessLogsReply, String> {
    if call.runtime == ProcessRuntime::Docker {
        return docker::logs(
            &docker::Docker,
            &ctx.roles.prefix,
            call,
            MAX_LOG_LINES,
            MAX_LOG_BYTES,
        )
        .map_err(|e| e.to_string());
    }
    let run = || -> Result<_, ActionError> {
        let at = Where::of(call.instance_id, call.production)?;
        on_target!(ctx, at, node => logs(&mut node, call).map_err(ActionError::from))
    };
    run().map_err(|error| error.to_string())
}

fn logs<P: Programs, F: Files>(
    node: &mut Node<P, F>,
    input: &ProcessLogs,
) -> Result<ProcessLogsReply, ProcessError> {
    if !(1..=MAX_LOG_LINES).contains(&input.lines) {
        return Err(invalid("the line count is 1 to 1,000"));
    }
    let unit = owned_unit(node, input.process_id, &input.name)?;
    let bytes = node
        .programs
        .read_journal(&unit, input.lines as usize, MAX_LOG_BYTES)
        .map_err(|e| logs_failed("logs".into(), Output::io(&e)))?;
    Ok(ProcessLogsReply {
        output: String::from_utf8_lossy(&bytes).into_owned(),
        unit,
    })
}

/// The journal unit of Process `process_id` named `name`, when this node has it and it carries the Process's marker:
/// the one unit a live stream of the Process may follow.
pub fn owned_journal(
    ctx: &Context,
    process_id: u64,
    name: &str,
    instance_id: Option<u64>,
    production: bool,
) -> Result<(String, Option<super::logs::journal::Guest>), String> {
    let resolve = || -> Result<_, ActionError> {
        let at = Where::of(instance_id, production)?;
        match at {
            Where::Node => {
                let mut node = node_with(ctx, System, Local);
                Ok((owned_unit(&mut node, process_id, name)?, None))
            }
            Where::Instance(id) => {
                let mut node = in_container(ctx, id)?;
                let unit = owned_unit(&mut node, process_id, name)?;
                Ok((unit, Some(node.programs.journal())))
            }
            Where::Release(id) => {
                let (mut node, _live) = in_release(ctx, id)?;
                let unit = owned_unit(&mut node, process_id, name)?;
                Ok((unit, Some(node.programs.journal())))
            }
        }
    };
    resolve().map_err(|error| error.to_string())
}

fn owned_unit<P: Programs, F: Files>(
    node: &mut Node<P, F>,
    process_id: u64,
    name: &str,
) -> Result<String, ProcessError> {
    let unit = unit_name(&node.prefix, process_id, name)?;
    if !node.owns_unit(process_id, &unit, "logs", logs_failed)? {
        return Err(ProcessError::NotFound {
            step: "logs".into(),
        });
    }
    Ok(unit)
}

/// A production release container's unit target, holding its release lock while `check::verify` runs.
struct ReleaseUnit {
    unit: check::Unit<Container, Container>,
    _live: std::sync::Arc<instance::Live>,
}

impl check::Checked for ReleaseUnit {
    fn label(&self) -> String {
        self.unit.label()
    }
    fn restart(&mut self) -> Result<(), String> {
        self.unit.restart()
    }
    fn read(&mut self) -> Result<check::Run, String> {
        self.unit.read()
    }
    fn health(&mut self) -> Option<Result<(), String>> {
        self.unit.health()
    }
    fn health_within(&self) -> std::time::Duration {
        self.unit.health_within()
    }
}

/// The placement of a Tool's dependent Process: on the node, in a development Instance container,
/// or in a production Instance's live release container.
fn dependent_where(p: &check::Dependent) -> Result<Where, ActionError> {
    Where::of(p.instance_id, p.is_production())
}

/// The restart-and-check targets of the Processes that use a Tool: each one's unit on the node,
/// in its development Instance's container, or in its production Instance's live release container.
pub fn dependent_targets(
    ctx: &Context,
    processes: &[check::Dependent],
) -> Result<Vec<Box<dyn check::Checked>>, ActionError> {
    let mut targets: Vec<Box<dyn check::Checked>> = Vec::new();
    let mut releases: std::collections::HashMap<u64, std::sync::Arc<instance::Live>> =
        std::collections::HashMap::new();
    for p in processes {
        p.validate()?;
        let unit =
            unit_name(&ctx.roles.prefix, p.process_id, &p.name).map_err(|e| e.to_string())?;
        let health_check = p.health_check.clone();
        match dependent_where(p)? {
            Where::Node => targets.push(Box::new(check::Unit {
                node: node_with(ctx, System, Local),
                process_id: p.process_id,
                unit,
                health_check,
            })),
            Where::Instance(id) => targets.push(Box::new(check::Unit {
                node: in_container(ctx, id)?,
                process_id: p.process_id,
                unit,
                health_check,
            })),
            Where::Release(id) => {
                let live = match releases.entry(id) {
                    std::collections::hash_map::Entry::Occupied(e) => e.get().clone(),
                    std::collections::hash_map::Entry::Vacant(e) => {
                        let (_, live) = in_release(ctx, id)?;
                        e.insert(std::sync::Arc::new(live)).clone()
                    }
                };
                let c = Container::new(live.project.clone(), live.name.clone());
                targets.push(Box::new(ReleaseUnit {
                    unit: check::Unit {
                        node: node_with(ctx, c.clone(), c),
                        process_id: p.process_id,
                        unit,
                        health_check,
                    },
                    _live: live,
                }));
            }
        }
    }
    Ok(targets)
}

#[derive(Debug, Deserialize)]
struct DefinitionsInput {
    instance_id: u64,
    /// The Instance's Processes, each a [`CreateInput`] without `instance_id`.
    processes: Vec<CreateInput>,
}

/// Params `{instance_id, processes}`. Removes every Process unit in the Instance's container
/// that is not in the list, with its environment file, then creates each listed Process in
/// order. Answers `{installed: [{process_id, unit, state}], removed: [unit]}`.
pub fn install_instance_definitions_action(
    ctx: &Context,
    params: &Value,
) -> Result<Value, ActionError> {
    let input: DefinitionsInput = parse(params)?;
    let mut placed = Vec::new();
    for mut p in input.processes {
        if p.instance_id.is_some_and(|i| i != input.instance_id) {
            return Err(invalid("each Process belongs to the Instance").into());
        }
        p.instance_id = Some(input.instance_id);
        placed.push(p);
    }
    let mut node = in_container(ctx, input.instance_id)?;
    let selection = selection_at(ctx, Where::Instance(input.instance_id))?;
    let placed = placed
        .into_iter()
        .map(|p| place(ctx, p, false, &selection))
        .collect::<Result<Vec<_>, _>>()?;
    install_definitions(&mut node, &environment_dir(ctx), placed).map_err(ActionError::from)
}

/// Installs a production Instance's Processes in one of its release containers, as
/// [`install_instance_definitions_action`] does in a development container: every other Process
/// unit goes, and each listed one is installed stopped and disabled, with the production
/// runtime's `PATH`. The release switch enables the ones that run.
pub fn install_release_definitions(
    ctx: &Context,
    container: &Container,
    instance_id: u64,
    processes: &[Value],
) -> Result<Value, ActionError> {
    let selection = instance::runtime(&container.project, &container.name)?;
    let mut placed = Vec::new();
    for p in processes {
        let mut input: CreateInput = parse(p)?;
        if input.instance_id.is_some_and(|i| i != instance_id) {
            return Err(invalid("each Process belongs to the Instance").into());
        }
        input.instance_id = Some(instance_id);
        input.start = false;
        placed.push(place(ctx, input, true, &selection)?);
    }
    let mut node = node_with(ctx, container.clone(), container.clone());
    install_definitions(&mut node, &environment_dir(ctx), placed).map_err(ActionError::from)
}

fn install_definitions<P: Programs, F: Files>(
    node: &mut Node<P, F>,
    environment_dir: &str,
    placed: Vec<Placed>,
) -> Result<Value, ProcessError> {
    let mut wanted = Vec::new();
    for p in &placed {
        let unit = unit_name(&node.prefix, p.spec.id, &p.spec.name)?;
        if placed.iter().filter(|o| o.spec.id == p.spec.id).count() > 1 {
            return Err(invalid("each Process id appears once"));
        }
        wanted.push(unit);
    }
    let mut removed = Vec::new();
    for (id, unit) in installed_units(node)? {
        if !wanted.contains(&unit) && remove_with_environment(node, environment_dir, id, &unit)? {
            removed.push(unit);
        }
    }
    let mut installed = Vec::new();
    // Fast path: when installing multiple stopped units (e.g. `instance.create` or `install_release_definitions`),
    // render and stage all environment files, then verify/install/daemon-reload them in one container exec.
    if placed.len() >= 2 && placed.iter().all(|p| !p.start) {
        let mut rendered = Vec::with_capacity(placed.len());
        for p in &placed {
            let files = render::render(&p.spec, &node.prefix, environment_dir)?;
            node.programs.check_account(&p.spec.user)?;
            rendered.push(files);
        }
        let mut written_envs = Vec::with_capacity(placed.len());
        for (p, files) in placed.iter().zip(&rendered) {
            let wrote = match &files.environment {
                Some((path, content)) => write_environment_file(
                    &mut node.files,
                    environment_dir,
                    p.spec.id,
                    path,
                    content,
                )?,
                None => false,
            };
            written_envs.push(wrote);
        }
        let pairs: Vec<(&Spec, &render::Files)> = placed
            .iter()
            .zip(&rendered)
            .map(|(p, f)| (&p.spec, f))
            .collect();
        if let Some(batch_res) = P::create_stopped_batch(node, &pairs) {
            match batch_res {
                Ok(outcomes) => {
                    for ((p, files), out) in placed.iter().zip(&rendered).zip(outcomes) {
                        let keep = files.environment.as_ref().map(|(path, _)| path.as_str());
                        if let Err(error) = prune_environment_files(
                            &mut node.files,
                            environment_dir,
                            p.spec.id,
                            keep,
                            converge_failed,
                        ) {
                            tracing::warn!(
                                process_id = p.spec.id,
                                unit = %files.unit,
                                %error,
                                "prune stale process environment files failed"
                            );
                        }
                        installed.push(json!({
                            "process_id": p.spec.id,
                            "unit": files.unit,
                            "state": out.state,
                        }));
                    }
                    return Ok(json!({"installed": installed, "removed": removed}));
                }
                Err(error) => {
                    for ((wrote, files), _) in written_envs.iter().zip(&rendered).zip(&placed) {
                        if *wrote && let Some((path, _)) = &files.environment {
                            drop_unreferenced(node, &files.unit, path);
                        }
                    }
                    return Err(error);
                }
            }
        } else {
            for ((wrote, files), _) in written_envs.iter().zip(&rendered).zip(&placed) {
                if *wrote && let Some((path, _)) = &files.environment {
                    drop_unreferenced(node, &files.unit, path);
                }
            }
        }
    }
    for p in placed {
        let id = p.spec.id;
        let out = create(node, environment_dir, p.spec, p.start)?;
        installed.push(json!({"process_id": id, "unit": out["unit"], "state": out["state"]}));
    }
    Ok(json!({"installed": installed, "removed": removed}))
}

/// The Process that `name` is the unit (without `.service`) or the container of, `<prefix>-process-<id>-<name>`.
pub fn process_of(prefix: &str, name: &str) -> Option<u64> {
    let rest = name.strip_prefix(prefix)?.strip_prefix("-process-")?;
    let (id, name) = rest.split_once('-')?;
    let id = id.parse().ok().filter(|id| *id > 0)?;
    orbit_proto::is_process_name(name).then_some(id)
}

/// The Processes that a `process.*` order changes now.
static CHANGING: Mutex<Vec<u64>> = Mutex::new(Vec::new());

/// Holds a Process in [`changing`] while an order changes it.
pub struct Change(u64);

impl Change {
    /// The Process that an order of `kind` with `params` changes, if it changes one.
    pub fn of(kind: &str, params: &Value) -> Option<Self> {
        let id = params["process_id"].as_u64()?;
        kind.starts_with("process.").then(|| {
            CHANGING
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push(id);
            Self(id)
        })
    }
}

impl Drop for Change {
    fn drop(&mut self) {
        let mut held = CHANGING.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(at) = held.iter().position(|id| *id == self.0) {
            held.swap_remove(at);
        }
    }
}

/// The Processes that an order changes now: one that is down just then did not end by itself.
pub fn changing() -> Vec<u64> {
    CHANGING
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

/// The Process units the system holds, with the id their marker names. A unit without a marker
/// that matches its name is not Orbit's and stays.
fn installed_units<P: Programs, F: Files>(
    node: &mut Node<P, F>,
) -> Result<Vec<(u64, String)>, ProcessError> {
    let units = node.units.clone();
    let names = node
        .files
        .list(&units)
        .map_err(|e| converge_failed("list-units".into(), Output::io(&e)))?;
    let mut found = Vec::new();
    for name in names {
        let Some(id) = name
            .strip_suffix(".service")
            .and_then(|name| process_of(&node.prefix, name))
        else {
            continue;
        };
        let text = node
            .files
            .read(&units.join(&name))
            .map_err(|e| converge_failed("inspect-unit".into(), Output::io(&e)))?;
        if text.is_some_and(|t| marked(&t, id)) {
            found.push((id, name));
        }
    }
    Ok(found)
}

impl From<ProcessError> for ActionError {
    fn from(error: ProcessError) -> Self {
        Self::from_parts(error.to_string(), Some(error.code().into()), None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    #[derive(Default)]
    struct Fake {
        calls: Vec<String>,
        /// Accounts `getent passwd` does not know.
        missing: Vec<String>,
        /// `systemctl is-active` output; defaults to `"active"`.
        active: Option<String>,
        /// `systemctl restart` fails, as for a command that does not start.
        restart_fails: bool,
        /// `systemd-analyze verify` refuses the candidate.
        verify_fails: bool,
    }

    impl Programs for Fake {
        fn run(&mut self, program: &str, arguments: &[&str]) -> Output {
            self.calls
                .push(format!("{program} {}", arguments.join(" ")));
            match (program, arguments) {
                ("systemctl", ["restart", _]) if self.restart_fails => Output {
                    exit_code: 1,
                    stdout: String::new(),
                    stderr: "Job failed".into(),
                },
                ("systemd-analyze", _) if self.verify_fails => Output {
                    exit_code: 1,
                    stdout: String::new(),
                    stderr: "bad unit".into(),
                },
                ("systemctl", ["is-active", _]) => {
                    let state = self.active.as_deref().unwrap_or("active");
                    Output {
                        exit_code: if state == "active" { 0 } else { 3 },
                        stdout: format!("{state}\n"),
                        stderr: String::new(),
                    }
                }
                ("getent", ["passwd", "--", user]) if self.missing.iter().any(|m| m == user) => {
                    Output {
                        exit_code: 2,
                        ..Output::default()
                    }
                }
                _ => Output::default(),
            }
        }

        fn read_journal(&self, _: &str, _: usize, _: usize) -> std::io::Result<Vec<u8>> {
            Ok(Vec::new())
        }
    }

    struct Sandbox {
        root: PathBuf,
        node: Node<Fake>,
        env: String,
    }

    impl Drop for Sandbox {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn sandbox() -> Sandbox {
        let root = std::env::temp_dir().join(format!("orbit-process-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(root.join("units")).unwrap();
        Sandbox {
            node: Node {
                prefix: "orbit".into(),
                units: root.join("units"),
                candidates: root.join("candidates"),
                programs: Fake::default(),
                files: Local,
            },
            env: root.join("env").display().to_string(),
            root,
        }
    }

    fn placed(params: Value) -> Placed {
        place(
            &crate::executor::tests::ctx(),
            serde_json::from_value(params).unwrap(),
            false,
            &instances::Runtime::Legacy,
        )
        .unwrap()
    }

    fn create_with(s: &mut Sandbox, params: Value) -> Result<Value, ProcessError> {
        let p = placed(params);
        create(&mut s.node, &s.env, p.spec, p.start)
    }

    #[test]
    fn create_installs_the_unit_and_a_root_only_environment_file() {
        let mut s = sandbox();
        let params = json!({
            "process_id": 3, "name": "web", "command": ["/usr/bin/sleep", "infinity"],
            "environment": {"SECRET": "hunter22"}, "start": true
        });
        let out = create_with(&mut s, params.clone()).unwrap();
        assert_eq!(out["unit"], "orbit-process-3-web.service");
        assert_eq!(out["changed"], true);
        assert_eq!(out["state"], "active");
        let unit = fs::read_to_string(s.node.units.join("orbit-process-3-web.service")).unwrap();
        assert!(unit.contains("X-Orbit-Process-ID=3\n"));
        assert!(unit.contains("User=orbit\n"));
        assert!(!unit.contains("hunter22"));
        let env = env_files(&s, 3);
        assert_eq!(env.len(), 1);
        let env = env[0].clone();
        assert!(unit.contains(&format!("EnvironmentFile={}\n", env.display())));
        assert!(
            fs::read_to_string(&env)
                .unwrap()
                .contains("SECRET=\"hunter22\"")
        );
        assert_eq!(
            fs::metadata(&env).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(
            s.node
                .programs
                .calls
                .contains(&"systemctl enable orbit-process-3-web.service".to_string())
        );

        // A repeat changes nothing and skips activation when already active; destroy takes both files.
        let out = create_with(&mut s, params).unwrap();
        assert_eq!(out["changed"], false);
        let target = Target {
            instance_id: None,
            process_id: 3,
            name: "web".into(),
        };
        let out = destroy(&mut s.node, &s.env, &target).unwrap();
        assert_eq!(out["removed"], true);
        assert!(!s.node.units.join("orbit-process-3-web.service").exists());
        assert!(!env.exists());
        assert!(!Path::new(&format!("{}/3", s.env)).exists());
    }

    /// The environment files of Process `id`.
    fn env_files(s: &Sandbox, id: u64) -> Vec<PathBuf> {
        let Ok(entries) = fs::read_dir(format!("{}/{id}", s.env)) else {
            return Vec::new();
        };
        let mut files: Vec<PathBuf> = entries.map(|e| e.unwrap().path()).collect();
        files.sort();
        files
    }

    fn unit_text(s: &Sandbox, unit: &str) -> String {
        fs::read_to_string(s.node.units.join(unit)).unwrap()
    }

    fn env_named_by(s: &Sandbox, unit: &str) -> String {
        let text = unit_text(s, unit);
        let path = text
            .lines()
            .find_map(|l| {
                l.strip_prefix("EnvironmentFile=")
                    .filter(|p| !p.starts_with('-'))
            })
            .expect("the unit names an environment file");
        fs::read_to_string(path).unwrap()
    }

    /// A changed environment whose unit does not start rolls back to the previous unit, which
    /// still reads its own environment file; the new file goes.
    #[test]
    fn a_failed_update_restores_the_previous_unit_with_its_environment() {
        let mut s = sandbox();
        let unit = "orbit-process-3-web.service";
        create_with(
            &mut s,
            json!({"process_id": 3, "name": "web", "command": ["/bin/old"],
                   "environment": {"TOKEN": "old"}, "start": true}),
        )
        .unwrap();
        let before = unit_text(&s, unit);
        let files_before = env_files(&s, 3);

        s.node.programs.restart_fails = true;
        let err = create_with(
            &mut s,
            json!({"process_id": 3, "name": "web", "command": ["/bin/new"],
                   "environment": {"TOKEN": "new"}, "start": true}),
        )
        .unwrap_err();
        assert_eq!(err.code(), "process.activation_failed", "{err}");
        assert_eq!(unit_text(&s, unit), before);
        assert!(env_named_by(&s, unit).contains("TOKEN=\"old\""));
        assert_eq!(env_files(&s, 3), files_before);

        // An empty environment that fails keeps the previous file as well.
        let err = create_with(
            &mut s,
            json!({"process_id": 3, "name": "web", "command": ["/bin/new"], "start": true}),
        )
        .unwrap_err();
        assert_eq!(err.code(), "process.activation_failed", "{err}");
        assert!(env_named_by(&s, unit).contains("TOKEN=\"old\""));

        // Once a change takes, the previous file goes.
        s.node.programs.restart_fails = false;
        create_with(
            &mut s,
            json!({"process_id": 3, "name": "web", "command": ["/bin/new"],
                   "environment": {"TOKEN": "new"}, "start": true}),
        )
        .unwrap();
        assert!(env_named_by(&s, unit).contains("TOKEN=\"new\""));
        assert_eq!(env_files(&s, 3).len(), 1);
        assert_ne!(env_files(&s, 3), files_before);

        // An update to no environment leaves no file.
        create_with(
            &mut s,
            json!({"process_id": 3, "name": "web", "command": ["/bin/new"], "start": true}),
        )
        .unwrap();
        assert!(!unit_text(&s, unit).contains("EnvironmentFile"));
        assert!(env_files(&s, 3).is_empty());
    }

    /// A refused candidate or a failed first create leaves no environment file behind.
    #[test]
    fn a_refused_change_leaves_the_environment_alone() {
        let mut s = sandbox();
        s.node.programs.verify_fails = true;
        let first = json!({"process_id": 4, "name": "web", "command": ["/bin/a"],
                           "environment": {"SECRET": "s1"}, "start": true});
        let err = create_with(&mut s, first.clone()).unwrap_err();
        assert!(
            matches!(err, ProcessError::CandidateInvalid { .. }),
            "{err}"
        );
        assert!(env_files(&s, 4).is_empty());

        s.node.programs.verify_fails = false;
        s.node.programs.restart_fails = true;
        assert!(create_with(&mut s, first.clone()).is_err());
        assert!(!s.node.units.join("orbit-process-4-web.service").exists());
        assert!(env_files(&s, 4).is_empty());

        s.node.programs.restart_fails = false;
        create_with(&mut s, first).unwrap();
        let files = env_files(&s, 4);
        s.node.programs.verify_fails = true;
        let err = create_with(
            &mut s,
            json!({"process_id": 4, "name": "web", "command": ["/bin/a"],
                   "environment": {"SECRET": "s2"}, "start": true}),
        )
        .unwrap_err();
        assert!(
            matches!(err, ProcessError::CandidateInvalid { .. }),
            "{err}"
        );
        assert_eq!(env_files(&s, 4), files);
        assert!(env_named_by(&s, "orbit-process-4-web.service").contains("SECRET=\"s1\""));
    }

    /// A unit with the Process's name that is not its own refuses the change before any
    /// environment file changes.
    #[test]
    fn a_name_collision_leaves_the_environment_alone() {
        let mut s = sandbox();
        fs::write(s.node.units.join("orbit-process-5-web.service"), "[Unit]\n").unwrap();
        let err = create_with(
            &mut s,
            json!({"process_id": 5, "name": "web", "command": ["/bin/a"],
                   "environment": {"SECRET": "s"}, "start": true}),
        )
        .unwrap_err();
        assert!(matches!(err, ProcessError::NameCollision { .. }), "{err}");
        assert!(env_files(&s, 5).is_empty());
    }

    #[test]
    fn create_without_start_installs_the_unit_stopped() {
        let mut s = sandbox();
        let params =
            json!({"process_id": 4, "name": "queue", "command": ["/bin/true"], "start": false});
        create_with(&mut s, params).unwrap();
        assert!(
            s.node
                .programs
                .calls
                .contains(&"systemctl disable --now orbit-process-4-queue.service".to_string())
        );
        assert!(!s.node.programs.calls.iter().any(|c| c.contains("restart")));
    }

    #[test]
    fn create_refuses_an_account_the_system_does_not_have() {
        let mut s = sandbox();
        s.node.programs.missing.push("ghost".into());
        let params = json!({"process_id": 4, "name": "queue", "user": "ghost",
                            "command": ["/bin/true"], "start": false});
        let err = create_with(&mut s, params).unwrap_err();
        assert!(matches!(err, ProcessError::Invalid { .. }), "{err}");
        assert!(!s.node.units.join("orbit-process-4-queue.service").exists());
    }

    #[test]
    fn repeat_create_on_unchanged_unit_skips_restart_when_already_in_desired_state() {
        let mut s = sandbox();
        let params = json!({
            "process_id": 6, "name": "worker", "command": ["/usr/bin/sleep", "infinity"],
            "start": true
        });
        create_with(&mut s, params.clone()).unwrap();

        // Unchanged unit already active with start=true: must not reload, enable, or restart.
        s.node.programs.calls.clear();
        s.node.programs.active = Some("active".into());
        let out = create_with(&mut s, params.clone()).unwrap();
        assert_eq!(out["changed"], false);
        assert_eq!(out["state"], "active");
        assert!(
            !s.node.programs.calls.iter().any(|c| c.contains("restart")
                || c.contains("enable")
                || c.contains("daemon-reload")),
            "unchanged active unit must not cycle: {:?}",
            s.node.programs.calls
        );

        // Unchanged unit that is inactive with start=true: must reload, enable, and restart.
        s.node.programs.calls.clear();
        s.node.programs.active = Some("inactive".into());
        create_with(&mut s, params.clone()).unwrap();
        assert!(
            s.node
                .programs
                .calls
                .contains(&"systemctl restart orbit-process-6-worker.service".to_string()),
            "inactive unit with start=true must restart: {:?}",
            s.node.programs.calls
        );

        // Unchanged unit already inactive with start=false: must not reload or disable.
        let mut stopped = params.clone();
        stopped["start"] = json!(false);
        s.node.programs.calls.clear();
        s.node.programs.active = Some("inactive".into());
        let out = create_with(&mut s, stopped.clone()).unwrap();
        assert_eq!(out["changed"], false);
        assert_eq!(out["state"], "inactive");
        assert!(
            !s.node
                .programs
                .calls
                .iter()
                .any(|c| c.contains("disable") || c.contains("daemon-reload")),
            "unchanged inactive unit with start=false must skip activation: {:?}",
            s.node.programs.calls
        );

        // Unchanged unit that is active with start=false: must reload and disable --now.
        s.node.programs.calls.clear();
        s.node.programs.active = Some("active".into());
        create_with(&mut s, stopped).unwrap();
        assert!(
            s.node
                .programs
                .calls
                .contains(&"systemctl disable --now orbit-process-6-worker.service".to_string()),
            "active unit with start=false must stop: {:?}",
            s.node.programs.calls
        );
    }

    #[test]
    fn check_container_running_refuses_missing_and_inactive_containers() {
        assert_eq!(check_container_running(Some("Running")), Ok(()));
        assert_eq!(
            check_container_running(None).unwrap_err().code(),
            "process.target_unavailable"
        );
        for inactive in ["Frozen", "Stopped", "Error"] {
            let err = check_container_running(Some(inactive)).unwrap_err();
            assert_eq!(err.code(), "process.target_inactive", "{inactive}: {err}");
            assert!(err.to_string().contains(inactive), "{inactive}: {err}");
        }
    }

    #[test]
    fn in_release_wakes_a_frozen_live_release() {
        let ctx = crate::executor::tests::ctx();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("release.lock");
        let lock = orbit_host::lock_exclusive(
            &orbit_host::NodeSystem::new(),
            path.to_str().unwrap(),
            std::time::Duration::ZERO,
        )
        .unwrap();
        let project = "orbit-releases";
        let name = "instance-7-aaaaaaaaaaaa";
        let live = instance::Live::new(lock, project.into(), name.into());
        let state = std::cell::Cell::new("Frozen");

        let (node, _live) = in_release_with(
            &ctx,
            7,
            live,
            |_, id, live| {
                assert_eq!(id, 7);
                assert_eq!(live.name, name);
                assert_eq!(state.replace("Running"), "Frozen");
                Ok(())
            },
            |container| {
                assert_eq!(container.name, name);
                Ok(Some(state.get().to_owned()))
            },
        )
        .unwrap_or_else(|error| panic!("a sleeping release should wake for a Process: {error}"));
        assert_eq!(node.programs.name, name);
        assert_eq!(node.programs.project, project);
    }

    #[test]
    fn an_instance_process_runs_as_the_app_account_with_the_container_path() {
        let ctx = crate::executor::tests::ctx();
        let p = placed(json!({
            "instance_id": 9, "process_id": 5, "name": "queue",
            "command": ["/usr/bin/php", "artisan", "queue:work"],
            "working_directory": "/srv/workspace", "environment_file": "/srv/workspace/.env",
            "start": false
        }));
        assert_eq!(p.spec.user, APP_USER);
        assert_eq!(
            p.spec.instance_env.as_deref(),
            Some("/etc/orbit/instance.env")
        );
        assert_eq!(
            p.spec.placement,
            Placement::Container {
                home: APP_HOME.into(),
                path: instances::path(&ctx.roles),
            }
        );
        let input: CreateInput = serde_json::from_value(json!({
            "instance_id": 9, "process_id": 5, "name": "queue", "user": "root",
            "command": ["/bin/true"], "start": false
        }))
        .unwrap();
        let err = place(&ctx, input, false, &instances::Runtime::Legacy)
            .err()
            .unwrap();
        assert!(err.message().starts_with("process.invalid"), "{err}");
    }

    /// A production Instance's Process runs in a release container with the `PATH` of the minors the release records,
    /// at the same path as in development.
    #[test]
    fn a_release_process_runs_with_the_release_selection_path() {
        let ctx = crate::executor::tests::ctx();
        let input: CreateInput = serde_json::from_value(json!({
            "instance_id": 9, "process_id": 5, "name": "queue", "command": ["php", "artisan", "queue:work"],
            "start": true
        }))
        .unwrap();
        let selection = instances::Runtime::Selected(instances::Selection {
            php: Some("8.5".into()),
            bun: Some("1.4".into()),
        });
        let p = place(&ctx, input, true, &selection).unwrap();
        assert_eq!(p.spec.instance_env, None);
        let path = instances::path_for(&ctx.roles, &selection);
        assert!(
            path.starts_with("/opt/orbit-runtime/php/8.5/bin:/opt/orbit-runtime/bun/1.4/bin:"),
            "{path}"
        );
        assert_eq!(
            p.spec.placement,
            Placement::Container {
                home: APP_HOME.into(),
                path
            }
        );
    }

    #[test]
    fn install_removes_other_process_units_and_installs_the_list_stopped() {
        let mut s = sandbox();
        // A copy's seed units: one Orbit Process unit, one unit Orbit did not write.
        fs::write(
            s.node.units.join("orbit-process-1-queue.service"),
            "[Unit]\nX-Orbit-Process-ID=1\n",
        )
        .unwrap();
        let seed_env = format!("{}/1/{}.env", s.env, "a".repeat(64));
        fs::create_dir_all(format!("{}/1", s.env)).unwrap();
        fs::write(&seed_env, "# Orbit Process 1\nA=1\n").unwrap();
        fs::write(s.node.units.join("orbit-process-2-web.service"), "[Unit]\n").unwrap();
        fs::write(s.node.units.join("orbit-frankenphp.service"), "[Unit]\n").unwrap();
        let list = vec![placed(json!({
            "instance_id": 9, "process_id": 7, "name": "queue",
            "command": ["/bin/true"], "environment": {"S": "x"}, "start": false
        }))];
        let out = install_definitions(&mut s.node, &s.env, list).unwrap();
        assert_eq!(out["removed"], json!(["orbit-process-1-queue.service"]));
        assert_eq!(out["installed"][0]["process_id"], 7);
        assert_eq!(out["installed"][0]["unit"], "orbit-process-7-queue.service");
        assert!(!s.node.units.join("orbit-process-1-queue.service").exists());
        assert!(!Path::new(&seed_env).exists());
        assert!(!Path::new(&format!("{}/1", s.env)).exists());
        assert!(s.node.units.join("orbit-process-2-web.service").exists());
        assert!(s.node.units.join("orbit-frankenphp.service").exists());
        let unit = fs::read_to_string(s.node.units.join("orbit-process-7-queue.service")).unwrap();
        assert!(
            unit.contains("User=www-data\nGroup=www-data\nUMask=0007\n"),
            "{unit}"
        );
        assert!(
            s.node
                .programs
                .calls
                .contains(&"systemctl disable --now orbit-process-7-queue.service".to_string())
        );

        // The same id twice is refused before anything changes.
        let twice = vec![
            placed(
                json!({"instance_id": 9, "process_id": 8, "name": "a", "command": ["/bin/true"], "start": false}),
            ),
            placed(
                json!({"instance_id": 9, "process_id": 8, "name": "b", "command": ["/bin/true"], "start": false}),
            ),
        ];
        assert!(matches!(
            install_definitions(&mut s.node, &s.env, twice),
            Err(ProcessError::Invalid { .. })
        ));
        assert!(s.node.units.join("orbit-process-7-queue.service").exists());
    }

    #[test]
    fn params_check_fields_and_targets() {
        assert!(parse::<Target>(&json!({"process_id": 1, "name": "web", "extra": 1})).is_ok());
        let input = parse::<CreateInput>(&json!({
            "process_id": 1, "name": "web", "command": ["true"], "start": true, "user_name": "root"
        }))
        .unwrap();
        assert!(input.user.is_none());
        let err = parse::<CreateInput>(&json!({
            "process_id": 1, "name": "web", "start": true
        }))
        .unwrap_err();
        assert!(err.message().starts_with("process.invalid"), "{err}");
        let t =
            parse::<Target>(&json!({"instance_id": 4, "process_id": 1, "name": "web"})).unwrap();
        assert_eq!(t.instance_id, Some(4));
        let mut s = sandbox();
        let bad = Target {
            instance_id: None,
            process_id: 0,
            name: "web".into(),
        };
        assert!(matches!(
            control_on(&mut s.node, &bad, Control::Start),
            Err(ProcessError::Invalid { .. })
        ));
        let missing = Target {
            instance_id: None,
            process_id: 9,
            name: "web".into(),
        };
        assert!(matches!(
            control_on(&mut s.node, &missing, Control::Start),
            Err(ProcessError::NotFound { .. })
        ));
    }

    #[test]
    fn dependent_where_routes_production_dependents_to_live_release() {
        let node: check::Dependent =
            serde_json::from_value(json!({"process_id": 1, "name": "svc"})).unwrap();
        let dev: check::Dependent =
            serde_json::from_value(json!({"process_id": 2, "name": "worker", "instance_id": 5}))
                .unwrap();
        let prod: check::Dependent = serde_json::from_value(
            json!({"process_id": 3, "name": "queue", "instance_id": 9, "flavor": "production"}),
        )
        .unwrap();
        assert_eq!(dependent_where(&node).unwrap(), Where::Node);
        assert_eq!(dependent_where(&dev).unwrap(), Where::Instance(5));
        assert_eq!(dependent_where(&prod).unwrap(), Where::Release(9));
    }

    #[test]
    fn logs_check_the_line_count_and_the_unit() {
        let mut s = sandbox();
        let read = |lines| ProcessLogs {
            instance_id: None,
            production: false,
            runtime: ProcessRuntime::Systemd,
            process_id: 5,
            name: "web".into(),
            lines,
        };
        assert!(matches!(
            logs(&mut s.node, &read(0)),
            Err(ProcessError::Invalid { .. })
        ));
        assert!(matches!(
            logs(&mut s.node, &read(1001)),
            Err(ProcessError::Invalid { .. })
        ));
        assert!(matches!(
            logs(&mut s.node, &read(10)),
            Err(ProcessError::NotFound { .. })
        ));
        fs::write(
            s.node.units.join("orbit-process-5-web.service"),
            "X-Orbit-Process-ID=5\n",
        )
        .unwrap();
        let out = logs(&mut s.node, &read(10)).unwrap();
        assert_eq!(out.output, "");
        assert_eq!(out.unit, "orbit-process-5-web.service");
    }

    #[test]
    fn resolves_programs_from_the_selected_minors_then_the_shared_bin() {
        let root = std::env::temp_dir().join(format!("orbit-resolve-{}", uuid::Uuid::new_v4()));
        let php_bin = root.join("php/8.5/bin");
        let bun_bin = root.join("bun/1.4/bin");
        let rt_bin = root.join("bin");
        for dir in [&php_bin, &bun_bin, &rt_bin] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::write(php_bin.join("php"), "").unwrap();
        fs::write(bun_bin.join("bun"), "").unwrap();
        fs::write(rt_bin.join("bun"), "").unwrap();
        fs::write(rt_bin.join("node"), "").unwrap();
        fs::write(rt_bin.join("vp"), "").unwrap();

        let php = php_bin.to_str().unwrap();
        let bun = bun_bin.to_str().unwrap();
        let bin = rt_bin.to_str().unwrap();
        let dirs = [php.to_owned(), bun.to_owned(), bin.to_owned()];
        // The selected Bun minor wins over the shared default.
        assert_eq!(
            resolve_in(vec!["bun".into(), "run".into(), "start".into()], &dirs)[0],
            format!("{bun}/bun")
        );
        // Without PHP selected, `php` stays a bare name for systemd's search path.
        assert_eq!(resolve_in(vec!["php".into()], &[bin.to_owned()])[0], "php");
        assert_eq!(
            resolve_in(
                vec![
                    "vp".into(),
                    "dev".into(),
                    "--host=0.0.0.0".into(),
                    "--port=5173".into(),
                    "--strictPort".into(),
                    "--base=/__orbit/vite/".into(),
                ],
                &dirs
            )[0],
            format!("{bin}/vp")
        );
        assert_eq!(
            resolve_in(vec!["node".into(), "server.js".into()], &dirs)[0],
            format!("{bin}/node")
        );
        assert_eq!(
            resolve_in(vec!["php".into(), "artisan".into()], &dirs)[0],
            format!("{php}/php")
        );
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn the_node_answers_for_root_and_missing_accounts() {
        let mut node = node_with(&crate::executor::tests::ctx(), System, Local);
        assert!(node.programs.check_account("root").is_ok());
        assert!(
            node.programs
                .check_account("orbit-no-such-account")
                .is_err()
        );
    }

    /// A real run against systemd, as root in a throwaway container:
    /// `<test binary> --ignored --exact executor::processes::tests::real_systemd_process_env --nocapture`.
    /// A worker reads `DB_*` from the Instance's `.env`; an update whose start fails (a drop-in
    /// refuses `TOKEN=new`) rolls back to the old unit, which starts again with its old
    /// environment; the journal with a DSN is written to `/tmp/orbit-proof-journal.txt` for the
    /// Hub's redaction.
    #[test]
    #[ignore = "needs root and systemd; run in a throwaway container"]
    fn real_systemd_process_env() {
        use std::{thread::sleep, time::Duration};
        let root = PathBuf::from("/tmp/orbit-proof");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        // An environment file is read only from an Instance's workspace, by a container unit.
        let workspace = PathBuf::from(orbit_proto::INSTANCE_WORKSPACE);
        fs::create_dir_all(&workspace).unwrap();
        fs::write(
            workspace.join(".env"),
            "APP_URL=https://proof.test\nDB_DATABASE=proofdb\nDB_PASSWORD=pg-proof-pass\n",
        )
        .unwrap();
        // As the agent places them: candidates and environment files under `/etc`, beside the units.
        let etc = PathBuf::from("/etc/orbitproof");
        let _ = fs::remove_dir_all(&etc);
        let env_dir = etc.join("processes").display().to_string();
        let unit = "orbitproof-process-41-worker.service";
        // The start fails while the unit's environment says TOKEN=new.
        let dropin = PathBuf::from(format!("/etc/systemd/system/{unit}.d"));
        fs::create_dir_all(&dropin).unwrap();
        fs::write(
            dropin.join("proof.conf"),
            "[Service]\nExecStartPre=/bin/sh -c 'test \"$TOKEN\" != new'\n",
        )
        .unwrap();
        let mut node = Node {
            prefix: "orbitproof".into(),
            units: UNITS.into(),
            candidates: etc.join("systemd-candidates"),
            programs: System,
            files: Local,
        };
        let script = "echo \"worker DB_DATABASE=$DB_DATABASE TOKEN=$TOKEN APP_URL=$APP_URL\"; \
                      echo \"connecting to postgres://app:$DB_PASSWORD@db:5432/$DB_DATABASE\"; \
                      exec sleep infinity";
        let spec = |token: &str| {
            let input: CreateInput = serde_json::from_value(json!({
                "process_id": 41, "name": "worker", "user": "daemon",
                "command": ["/bin/sh", "-c", script],
                "environment": {"TOKEN": token},
                "environment_file": workspace.join(".env"),
                "start": true
            }))
            .unwrap();
            let mut spec = place(
                &crate::executor::tests::ctx(),
                input,
                false,
                &instances::Runtime::Legacy,
            )
            .unwrap()
            .spec;
            spec.placement = Placement::Container {
                home: root.display().to_string(),
                path: "/usr/bin:/bin".into(),
            };
            spec
        };
        let journal = |node: &mut Node<System, Local>| {
            sleep(Duration::from_secs(2));
            let out = logs(
                node,
                &ProcessLogs {
                    instance_id: None,
                    production: false,
                    runtime: ProcessRuntime::Systemd,
                    process_id: 41,
                    name: "worker".into(),
                    lines: 20,
                },
            )
            .unwrap();
            out.output
        };
        let show_env = |label: &str| {
            let files = fs::read_dir(format!("{env_dir}/41"))
                .map(|d| {
                    d.map(|e| e.unwrap().file_name().into_string().unwrap())
                        .collect()
                })
                .unwrap_or_else(|_| Vec::<String>::new());
            println!("{label}: environment files {files:?}");
            files
        };

        let out = create(&mut node, &env_dir, spec("old"), true).unwrap();
        println!("create TOKEN=old: {out}");
        let first = journal(&mut node);
        assert!(
            first.contains("worker DB_DATABASE=proofdb TOKEN=old APP_URL=https://proof.test"),
            "{first}"
        );
        let before = show_env("after create");
        assert_eq!(before.len(), 1);

        let err = create(&mut node, &env_dir, spec("new"), true).unwrap_err();
        println!("update TOKEN=new: {err}");
        assert_eq!(err.code(), "process.activation_failed", "{err}");
        let state = unit::status(&mut node, 41, unit).unwrap();
        println!("state after rollback: {state}");
        assert_eq!(state, "active");
        let text = fs::read_to_string(format!("{UNITS}/{unit}")).unwrap();
        assert!(text.contains(&before[0]), "the old unit names its old file");
        assert_eq!(show_env("after failed update"), before);
        let now = journal(&mut node);
        let newest = now
            .lines()
            .find(|l| l.contains("worker DB_DATABASE"))
            .unwrap();
        println!("newest worker line: {newest}");
        assert!(newest.contains("TOKEN=old"), "{now}");
        fs::write("/tmp/orbit-proof-journal.txt", &now).unwrap();

        let target = Target {
            instance_id: None,
            process_id: 41,
            name: "worker".into(),
        };
        fs::remove_dir_all(&dropin).unwrap();
        println!(
            "destroy: {}",
            destroy(&mut node, &env_dir, &target).unwrap()
        );
        assert!(show_env("after destroy").is_empty());
        assert!(!Path::new(&format!("{env_dir}/41")).exists());
    }
}
