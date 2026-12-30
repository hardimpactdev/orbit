//! A docker Process: one container on the node, named `<prefix>-process-<id>-<name>` and labelled with its owner. The
//! image is the Process's version: `process.update` with a new image pulls it, replaces the container, checks it with
//! the shared step ([`super::check`]) and, when the check fails, switches back to the previous container with its own
//! image, settings and writable layer.
//!
//! `process.start`, `stop` and `restart` start, stop (the container stays) and restart the container; `process.destroy`
//! removes it and every parked container of the Process, and keeps their volumes; `process.logs` reads its newest
//! lines through the Docker Engine API with the systemd path's cut rule.
//!
//! Ported from the old Orbit agent: the ownership labels and their check, the start, stop and restart, and the removal of
//! every artifact of the Process from `apps/agent/src/commands/processes.rs` (`owned_container`, `control`, `remove`,
//! `logs`), and the pull and replace from `apps/agent/crates/docker` (`docker.image.ensure`, `docker.container.ensure`
//! with `create`), now [`orbit_docker`]. The replace keeps the previous container parked until the check passes
//! using the Docker Engine API.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;
use std::time::Duration;

use orbit_docker::{Mount, Port, Restart, Spec};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use super::check::{self, Checked, Failure, HealthCheck, Revert, Run, Timing, Wait};
use super::journal::{MAX_ENTRY_TEXT_BYTES, MESSAGE_CUT};
use super::render;
use super::unit::{
    Control, Files as _, Local, Output, ProcessError, converge_failed, invalid, logs_failed,
    remove_failed, restart_failed, start_failed, stop_failed, unit_name,
};
use crate::executor::logs::docker::{self as docker_logs, Piece};
use orbit_docker::reconcile as engine;

/// The labels that mark a container as a Process's own, as the old Orbit agent set them.
pub const MANAGED: &str = "orbit.managed";
pub const KIND: &str = "orbit.container.kind";
pub(super) const CONFINED_KIND: &str = "process-confined";
pub const PROCESS_ID: &str = "orbit.process.id";
/// SHA-256 of the container spec, so removing or clearing environment variables recreates the container.
pub const SPEC: &str = "orbit.process.spec";

/// The code of a replacement that did not read back as ordered; the replace has restored the previous container.
const READBACK_MISMATCH: &str = "docker.readback_mismatch";
/// The codes `orbit-docker` refuses a request with before it changes anything.
const REFUSED: &[&str] = &["docker.input_invalid", "docker.mount_invalid"];

/// How long a pull may take.
const PULL_SECONDS: u64 = 600;
/// How long one container change may take.
const CHANGE_SECONDS: u64 = 180;
/// How long a start, stop or restart may take.
const CONTROL_SECONDS: u64 = 60;
/// How long the check of a container's files may take.
const CHECK_SECONDS: u64 = 60;
/// How long a one-shot logs read may take.
const LOGS_SECONDS: u64 = 30;
/// Health window after the 5-second stability check for a replacement candidate with an
/// Orbit-provided `startup.healthcheck_command`, an observed Docker `HEALTHCHECK`, and no
/// explicit Process `health_check`. Allows an early first probe plus two 30-second Docker
/// probe intervals (t35 and t65) to finish with timeout margin.
const STARTUP_DOCKER_HEALTH_SECONDS: u64 = 75;

/// A docker Process as `process.create` and `process.update` name it.
#[derive(Debug, Clone, Deserialize)]
pub struct DockerInput {
    pub process_id: u64,
    pub name: String,
    /// Always `docker`.
    pub runtime: String,
    /// `repository@sha256:<64 hex>`: the version.
    pub image: String,
    /// Literal arguments in place of the image's `CMD`; the image's `ENTRYPOINT` stays.
    #[serde(default)]
    pub command: Option<Vec<String>>,
    /// Values reach the container only through a root-only file.
    #[serde(default)]
    pub environment: BTreeMap<String, String>,
    /// `[{type: bind | volume, source, target, read_only}]`.
    #[serde(default)]
    pub mounts: Vec<Value>,
    /// `[{host_ip, host_port, container_port}]`, TCP.
    #[serde(default)]
    pub ports: Vec<Value>,
    /// `no`, `always` or `unless-stopped` (the default).
    #[serde(default)]
    pub restart_policy: Option<String>,
    #[serde(default)]
    pub health_check: Option<HealthCheck>,
    #[serde(default)]
    pub startup: Option<orbit_proto::docker::DockerStartup>,
    /// On `process.update`, the previous spec's health check, used to verify the restored
    /// container when the replacement fails and rolls back.
    #[serde(default)]
    pub previous_health_check: Option<HealthCheck>,
    #[serde(default)]
    pub egress: Option<Vec<orbit_proto::docker::EgressGrant>>,
    pub start: bool,
}

/// Whether `params` name a docker Process.
pub fn is_docker(params: &Value) -> bool {
    matches!(
        params.get("runtime").and_then(Value::as_str),
        Some("docker" | orbit_proto::docker::CONFINED_RUNTIME)
    )
}

impl DockerInput {
    fn container(&self, prefix: &str) -> Result<String, ProcessError> {
        let unit = unit_name(prefix, self.process_id, &self.name)?;
        Ok(unit.trim_end_matches(".service").to_owned())
    }

    fn validate(&self) -> Result<(String, String), ProcessError> {
        if self
            .egress
            .as_ref()
            .is_some_and(|g| self.startup.is_some() || !orbit_proto::docker::valid_egress(g))
        {
            return Err(invalid("egress"));
        }
        // A startup configuration carries its own command.
        if self
            .command
            .as_ref()
            .is_some_and(|c| self.startup.is_some() || !orbit_proto::docker::valid_command(c))
        {
            return Err(invalid("command"));
        }
        if self.runtime
            != if self.egress.is_some() {
                orbit_proto::docker::CONFINED_RUNTIME
            } else {
                "docker"
            }
        {
            return Err(invalid("runtime"));
        }
        if !orbit_proto::docker::reference_ok(&self.image) {
            return Err(invalid("image is repository@sha256:<digest>"));
        }
        let (repository, digest) = self
            .image
            .rsplit_once('@')
            .filter(|(_, d)| d.starts_with("sha256:"))
            .ok_or_else(|| invalid("image is repository@sha256:<digest>"))?;
        if self.environment.iter().any(|(k, v)| {
            k.is_empty()
                || !k.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
                || !k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                || v.contains(['\n', '\r', '\0'])
        }) {
            return Err(invalid("environment"));
        }
        if let Some(check) = &self.health_check {
            check.validate().map_err(|e| invalid(&e.to_string()))?;
        }
        if let Some(check) = &self.previous_health_check {
            check.validate().map_err(|e| invalid(&e.to_string()))?;
        }
        if let Some(startup) = &self.startup
            && (!startup.valid_files()
                || !startup.valid_healthcheck()
                || !startup.valid_check()
                || (startup.host_network && !self.ports.is_empty()))
        {
            return Err(invalid("startup"));
        }
        Ok((repository.to_owned(), digest.to_owned()))
    }
}

/// What the engine reads of a container.
#[derive(Debug, Clone, PartialEq)]
pub struct Found {
    pub image: String,
    pub status: String,
    pub started_at: String,
    /// The `orbit.process.id` label when the container carries Orbit's marks.
    pub owner: Option<String>,
    /// Docker's own `HEALTHCHECK` status when the image or container defines one: `starting`, `healthy` or `unhealthy`.
    pub health: Option<String>,
}

/// A previous container parked beside its replacement.
pub trait Parked {
    fn commit(self: Box<Self>) -> Result<(), String>;
    fn restore(self: Box<Self>) -> Result<(), String>;
}

/// The Docker Engine. Tests answer for it.
pub trait Engine {
    /// Whether the node has evidence of a Docker installation, even with its daemon stopped.
    fn installed(&self) -> bool;
    fn read(&self, name: &str) -> Result<Option<Found>, String>;
    fn pull(&self, repository: &str, digest: &str) -> Result<(), String>;
    /// Whether `command` accepts the image and files of `order`, in a container of its own.
    fn check(&self, order: &Order, command: &[String]) -> Result<(), String>;
    /// Creates or converges the container; answers the changes and the parked previous container after a replace.
    fn apply(&self, order: Order) -> Result<(u32, Option<Box<dyn Parked>>), orbit_docker::Failure>;
    /// Runs the health check in the container.
    fn health(&self, name: &str, command: &[String]) -> Result<(), String>;
    /// Starts, stops (the container stays) or restarts the container.
    fn control(&self, name: &str, control: Control) -> Result<(), String>;
    /// Removes the container, running or not, and keeps its volumes.
    fn remove(&self, name: &str, process_id: u64) -> Result<(), String>;
    /// Every container that carries Process `process_id`'s marks, parked ones included.
    fn names(&self, process_id: u64) -> Result<Vec<String>, String>;
    /// The container's newest `lines` lines, oldest first, each cut after 256 KiB, together at most `budget` bytes.
    fn logs(&self, name: &str, lines: usize, budget: usize) -> Result<Vec<Piece>, String>;
}

/// The node's Docker Engine through [`orbit_docker`].
pub struct Docker;

impl Parked for engine::Held {
    fn commit(self: Box<Self>) -> Result<(), String> {
        engine::run(Duration::from_secs(CHANGE_SECONDS), async |client| {
            (*self).commit(&client).await
        })
        .map_err(|f| failure("commit", f))
    }

    fn restore(self: Box<Self>) -> Result<(), String> {
        engine::run(Duration::from_secs(CHANGE_SECONDS), async |client| {
            (*self).restore(&client).await
        })
        .map_err(|f| failure("restore", f))
    }
}

fn failure(step: &str, error: orbit_docker::Failure) -> String {
    tracing::warn!(step, %error, "docker step failed");
    error.to_string()
}

fn labels(process_id: u64, kind: &str) -> BTreeMap<String, String> {
    BTreeMap::from([
        (MANAGED.into(), "true".into()),
        (KIND.into(), kind.into()),
        (PROCESS_ID.into(), process_id.to_string()),
    ])
}

pub(in crate::executor) fn process_owner(meta: &orbit_docker::ContainerMeta) -> Option<&str> {
    if meta.labels.get(MANAGED)?.as_str() == "true"
        && matches!(meta.labels.get(KIND)?.as_str(), "process" | CONFINED_KIND)
    {
        meta.labels.get(PROCESS_ID).map(String::as_str)
    } else {
        None
    }
}

fn check_replacement(
    meta: &orbit_docker::ContainerMeta,
    owner: &str,
    confined: bool,
) -> Result<(), orbit_docker::Failure> {
    if process_owner(meta) != Some(owner) {
        return Err(orbit_docker::Failure::new("docker.container_not_owned"));
    }
    if !confined
        && (meta.process_network.is_some()
            || meta
                .labels
                .get(KIND)
                .is_some_and(|kind| kind == CONFINED_KIND))
    {
        return Err(orbit_docker::Failure {
            previous: orbit_docker::Previous::Unchanged,
            ..orbit_docker::Failure::new("docker.egress_required")
        });
    }
    Ok(())
}

/// Whether Docker can run on this node: its socket or its daemon's program is there. Leftover data is not Docker.
pub(crate) fn present() -> bool {
    docker_present_in(Path::new("/"))
}

fn docker_installed_in(root: &Path) -> bool {
    docker_present_in(root) || exists_in(root, &["/var/lib/docker"])
}

fn docker_present_in(root: &Path) -> bool {
    exists_in(
        root,
        &[
            orbit_docker::SOCKET,
            "/usr/bin/dockerd",
            "/usr/local/bin/dockerd",
            "/sbin/dockerd",
            "/usr/sbin/dockerd",
        ],
    )
}

fn exists_in(root: &Path, paths: &[&str]) -> bool {
    // A failed path check cannot establish that Docker is absent.
    paths.iter().any(|path| {
        root.join(path.trim_start_matches('/'))
            .try_exists()
            .unwrap_or(true)
    })
}

impl Engine for Docker {
    fn installed(&self) -> bool {
        docker_installed_in(Path::new("/"))
    }

    fn read(&self, name: &str) -> Result<Option<Found>, String> {
        engine::run(Duration::from_secs(10), async |client| {
            client.inspect(name).await
        })
        .map(|found| {
            found.map(|meta| {
                let owner = process_owner(&meta).map(str::to_owned);
                Found {
                    image: meta.image,
                    status: meta.status,
                    started_at: meta.started_at,
                    owner,
                    health: meta.health,
                }
            })
        })
        .map_err(|f| failure("read", f))
    }

    fn pull(&self, repository: &str, digest: &str) -> Result<(), String> {
        let reference = format!("{repository}@{digest}");
        engine::within(Duration::from_secs(PULL_SECONDS), async |client| {
            client.ensure_image(&reference).await
        })
        .map_err(|f| failure("pull", f))
    }

    fn check(&self, order: &Order, command: &[String]) -> Result<(), String> {
        let name = format!("{}.check-{}", order.name, uuid::Uuid::new_v4().simple());
        engine::run(Duration::from_secs(CHECK_SECONDS), async |client| {
            client.check(&name, &order.spec, command).await
        })
        .map_err(|f| failure("check", f))
    }

    fn apply(&self, order: Order) -> Result<(u32, Option<Box<dyn Parked>>), orbit_docker::Failure> {
        engine::run(Duration::from_secs(CHANGE_SECONDS), async |client| {
            let confined = order.spec.process_egress.is_some();
            engine::converge_verified(
                &client,
                &order.name,
                order.spec,
                order.state,
                |found| check_replacement(found, &order.owner, confined),
                super::egress::verify,
            )
            .await
        })
        .map(|(changes, held)| (changes, held.map(|held| Box::new(held) as Box<dyn Parked>)))
    }

    fn health(&self, name: &str, command: &[String]) -> Result<(), String> {
        engine::within(Duration::from_secs(10), async |client| {
            client.exec(name, None, command, &[]).await
        })
        .map_err(|f| failure("health", f))
    }

    fn control(&self, name: &str, control: Control) -> Result<(), String> {
        engine::run(Duration::from_secs(CONTROL_SECONDS), async |client| {
            match control {
                Control::Start => {
                    client.start(name).await?;
                }
                Control::Stop => return client.stop(name).await.map(drop),
                Control::Restart => client.restart(name).await?,
            }
            let found = client
                .inspect(name)
                .await?
                .ok_or(orbit_docker::Failure::new(READBACK_MISMATCH))?;
            super::egress::verify(&found)
        })
        .map_err(|f| failure("control", f))
    }

    fn remove(&self, name: &str, process_id: u64) -> Result<(), String> {
        engine::run(Duration::from_secs(CONTROL_SECONDS), async |client| {
            if let Some(meta) = client.inspect(name).await? {
                if process_owner(&meta) != Some(&process_id.to_string()) {
                    return Err(orbit_docker::Failure::new("docker.container_not_owned"));
                }
                client.remove(&meta).await?;
            }
            Ok(())
        })
        .map_err(|f| failure("remove", f))
    }

    fn names(&self, process_id: u64) -> Result<Vec<String>, String> {
        engine::run(Duration::from_secs(30), async |client| {
            let mut names = client.containers(&labels(process_id, "process")).await?;
            names.extend(
                client
                    .containers(&labels(process_id, CONFINED_KIND))
                    .await?,
            );
            Ok(names)
        })
        .map_err(|f| failure("list", f))
    }

    fn logs(&self, name: &str, lines: usize, budget: usize) -> Result<Vec<Piece>, String> {
        docker_logs::read_tail(
            orbit_docker::SOCKET,
            name,
            lines,
            MAX_ENTRY_TEXT_BYTES,
            budget,
            Duration::from_secs(LOGS_SECONDS),
        )
        .map_err(|f| {
            tracing::warn!(container = name, failed = ?f, "docker logs read failed");
            "docker.logs_unavailable".to_owned()
        })
    }
}

/// Where a docker Process's files live on the node.
pub struct Place<'a> {
    pub prefix: &'a str,
    /// `/etc/<prefix>/processes`: the root-only environment files.
    pub environment_dir: &'a str,
    /// The node holds development Instances (app-dev), whose Processes start on demand: `always` becomes
    /// `unless-stopped`, so a Process a person stopped stays down after a reboot.
    pub on_demand: bool,
}

fn docker_failed(step: &str, code: String) -> ProcessError {
    converge_failed(
        step.into(),
        Output {
            exit_code: 1,
            stdout: String::new(),
            stderr: code,
        },
    )
}

/// The error of a step of `process.update` before it touches the container: the current one still runs, so the Hub keeps the
/// Process as it was.
fn unchanged(error: ProcessError) -> ProcessError {
    match error {
        ProcessError::ConvergeFailed { step, output } => ProcessError::Invalid {
            check: format!(
                "{step}: {}",
                orbit_redact::redact_credentials(&output.stderr)
            ),
        },
        error => error,
    }
}

/// SHA-256 of the container spec [`order`] applies (Orbit's `DockerProcessRenderer::specHash`),
/// stored in [`SPEC`] so removing or clearing environment variables (or any other spec change)
/// triggers container recreation even though Docker merges image defaults into `Config.Env`.
fn spec_hash(input: &DockerInput, restart: &str) -> String {
    let mut canonical = json!({
        "image": input.image,
        "environment": input.environment,
        "mounts": input.mounts,
        "ports": input.ports,
        "restart": restart,
    });
    // Only when present, so a container made before this member existed keeps its hash.
    if let Some(command) = &input.command {
        canonical["command"] = json!(command);
    }
    if let Some(egress) = &input.egress {
        canonical["egress"] = json!(egress);
    }
    if let Some(startup) = &input.startup {
        canonical["startup"] = json!(startup);
    }
    format!("{:x}", Sha256::digest(canonical.to_string().as_bytes()))
}

/// The typed configuration for a Process container.
pub struct Order {
    name: String,
    owner: String,
    spec: Spec,
    state: engine::State,
}

fn order(
    input: &DockerInput,
    name: &str,
    on_demand: bool,
    prefix: &str,
) -> Result<Order, ProcessError> {
    let restart = match input.restart_policy.as_deref().unwrap_or("unless-stopped") {
        "no" => Restart::No,
        "always" if !on_demand => Restart::Always,
        "always" | "unless-stopped" => Restart::UnlessStopped,
        _ => return Err(invalid("restart_policy")),
    };
    let owner = input.process_id.to_string();
    let mut labels = labels(
        input.process_id,
        if input.egress.is_some() {
            CONFINED_KIND
        } else {
            "process"
        },
    );
    labels.insert(SPEC.into(), spec_hash(input, restart.as_str()));
    let mounts: Vec<Mount> = input
        .mounts
        .iter()
        .map(|mount| serde_json::from_value(mount.clone()))
        .collect::<Result<_, _>>()
        .map_err(|_| invalid("mounts"))?;
    let ports: Vec<Port> = input
        .ports
        .iter()
        .map(|port| serde_json::from_value(port.clone()))
        .collect::<Result<_, _>>()
        .map_err(|_| invalid("ports"))?;
    Ok(Order {
        name: name.into(),
        owner,
        state: if input.start {
            engine::State::Running
        } else {
            engine::State::Stopped
        },
        spec: Spec {
            image: input.image.clone(),
            labels,
            mounts,
            ports,
            restart,
            command: match &input.startup {
                Some(startup) => startup.command.clone(),
                None => input.command.clone(),
            },
            files: input
                .startup
                .as_ref()
                .map_or_else(BTreeMap::new, |startup| startup.files.clone()),
            host_network: input
                .startup
                .as_ref()
                .is_some_and(|startup| startup.host_network),
            process_egress: input
                .egress
                .clone()
                .map(|g| (super::egress::device(prefix), g)),
            host_inspection: input
                .startup
                .as_ref()
                .and_then(|startup| startup.host_inspection),
            healthcheck_command: input
                .startup
                .as_ref()
                .and_then(|startup| startup.healthcheck_command.clone()),
            environment: input
                .environment
                .iter()
                .map(|(key, value)| format!("{key}={value}"))
                .collect(),
            ..Default::default()
        },
    })
}

/// Has the image accept the files of `order` before a container with them replaces the current one.
fn check_files(
    engine: &dyn Engine,
    input: &DockerInput,
    order: &Order,
) -> Result<(), ProcessError> {
    let startup = input.startup.as_ref();
    match startup.and_then(|startup| startup.check_command.as_deref()) {
        Some(command) => engine
            .check(order, command)
            .map_err(|c| docker_failed("check", c)),
        None => Ok(()),
    }
}

/// Candidate environment file staged for a docker `process.create` or `process.update`.
struct StagedEnv {
    path: String,
    /// Whether this call wrote `path`; when `false`, the running container already uses it, so a
    /// refusal or rollback must leave it alone.
    written: bool,
}

impl StagedEnv {
    /// Removes the candidate file this call wrote, and removes the Process's folder if it is now
    /// empty (leaving any earlier container's file untouched).
    fn discard(self, environment_dir: &str, id: u64) {
        if !self.written {
            return;
        }
        let _ = Local.remove(Path::new(&self.path));
        let folder = render::environment_folder(environment_dir, id);
        let _ = Local.remove_dir(Path::new(&folder));
    }
}

/// Writes the Process's root-only environment file at its content-addressed path
/// `<environment_dir>/<id>/<sha256>.env` (matching systemd). Clearing the environment leaves any
/// existing file alone until the new container is verified and committed.
fn stage_environment(
    input: &DockerInput,
    place: &Place<'_>,
) -> Result<Option<StagedEnv>, ProcessError> {
    if input.environment.is_empty() {
        return Ok(None);
    }
    let mut content = render::environment_marker(input.process_id);
    for (k, v) in &input.environment {
        let _ = writeln!(content, "{k}={v}");
    }
    let path = render::environment_path(place.environment_dir, input.process_id, &content);
    let written = super::write_environment_file(
        &mut Local,
        place.environment_dir,
        input.process_id,
        &path,
        &content,
    )?;
    Ok(Some(StagedEnv { path, written }))
}

/// The container when it is the Process's own; a container of that name with another owner is refused.
fn owned(engine: &dyn Engine, name: &str, process_id: u64) -> Result<Option<Found>, ProcessError> {
    let found = engine.read(name).map_err(|c| docker_failed("read", c))?;
    match found {
        Some(f) if f.owner.as_deref() != Some(process_id.to_string().as_str()) => {
            Err(ProcessError::NameCollision {
                step: "read".into(),
                artifact: name.into(),
            })
        }
        other => Ok(other),
    }
}

fn state(engine: &dyn Engine, name: &str) -> String {
    match engine.read(name) {
        Ok(Some(f)) => f.status,
        Ok(None) => "absent".into(),
        Err(_) => "unknown".into(),
    }
}

/// `process.create` of a docker Process: pull the image and create (or converge) the container.
pub fn create(
    engine: &dyn Engine,
    place: &Place<'_>,
    input: &DockerInput,
) -> Result<Value, ProcessError> {
    let (repository, digest) = input.validate()?;
    let name = input.container(place.prefix)?;
    let existed = owned(engine, &name, input.process_id)?.is_some();
    engine
        .pull(&repository, &digest)
        .map_err(|c| docker_failed("pull", c))?;
    let order = order(input, &name, place.on_demand, place.prefix)?;
    check_files(engine, input, &order)?;
    let staged = stage_environment(input, place)?;
    let (changes, parked) = match engine.apply(order) {
        Ok(applied) => applied,
        Err(c) => {
            if let Some(s) = staged {
                s.discard(place.environment_dir, input.process_id);
            }
            return Err(docker_failed("create", c.to_string()));
        }
    };
    if input.start
        && input.startup.is_some()
        && let Some(health_check) = &input.health_check
    {
        let mut container = Container {
            engine,
            name: name.clone(),
            health_check: Some(health_check.clone()),
            previous_health_check: None,
            docker_health: None,
            docker_health_window: DockerHealthWindow::Standard,
        };
        let timing = Timing {
            settle: Duration::ZERO,
            ..Timing::DEFAULT
        };
        if let Err(error) = check::check(&mut container, &check::Clock::new(), timing) {
            // The unready container goes: a replaced one comes back, a new one is removed with its environment file.
            let undone = match parked {
                Some(parked) => parked.restore().map_err(|c| docker_failed("restore", c)),
                None if !existed => engine
                    .remove(&name, input.process_id)
                    .map_err(|c| docker_failed("remove", c)),
                None => Ok(()),
            };
            if let Some(s) = staged {
                s.discard(place.environment_dir, input.process_id);
            }
            undone?;
            return Err(docker_failed("readiness", error));
        }
    }
    if let Some(parked) = parked {
        parked.commit().map_err(|c| docker_failed("commit", c))?;
    }
    let keep = staged.as_ref().map(|s| s.path.as_str());
    let environment_left = super::prune_environment_files(
        &mut Local,
        place.environment_dir,
        input.process_id,
        keep,
        converge_failed,
    )
    .is_err();
    Ok(json!({
        "container": name,
        "image": input.image,
        "changed": changes > 0,
        "state": state(engine, &name),
        "environment_left": environment_left,
    }))
}

/// `process.update` of a docker Process. A new image (or any other change) replaces the container; a running Process
/// is then checked, and a failed check brings the previous container back (`process.upgrade_rolled_back`).
pub fn update(
    engine: &dyn Engine,
    place: &Place<'_>,
    input: &DockerInput,
    wait: &dyn Wait,
    timing: Timing,
) -> Result<Value, ProcessError> {
    let (repository, digest) = input.validate()?;
    let name = input.container(place.prefix)?;
    let Some(before) = owned(engine, &name, input.process_id).map_err(unchanged)? else {
        return Err(ProcessError::NotFound {
            step: "read".into(),
        });
    };
    engine
        .pull(&repository, &digest)
        .map_err(|c| unchanged(docker_failed("pull", c)))?;
    let order = order(input, &name, place.on_demand, place.prefix)?;
    check_files(engine, input, &order).map_err(unchanged)?;
    let staged = stage_environment(input, place).map_err(unchanged)?;
    let (changes, parked) = match engine.apply(order) {
        Ok(applied) => applied,
        // Keep the candidate failure and confirm the previous container still runs as restored.
        Err(code) if code.previous == orbit_docker::Previous::Restored => {
            if let Some(s) = staged {
                s.discard(place.environment_dir, input.process_id);
            }
            return Err(match engine.read(&name) {
                Ok(Some(now))
                    if now.image == before.image
                        && engine::restored_as_before(&before.status, &now.status) =>
                {
                    ProcessError::UpgradeRolledBack {
                        detail: format!(
                            "{name} did not run on {} ({code}); it runs {} again",
                            input.image, before.image
                        ),
                    }
                }
                _ => ProcessError::RollbackFailed {
                    step: "switch-back".into(),
                    output: Output {
                        exit_code: 1,
                        stdout: String::new(),
                        stderr: format!("{code}; {name} does not run {} as before", before.image),
                    },
                },
            });
        }
        Err(code) => {
            if let Some(s) = staged {
                s.discard(place.environment_dir, input.process_id);
            }
            // `orbit-docker` says when it did not touch the container: the current one still runs.
            if REFUSED.contains(&code.code) || code.previous == orbit_docker::Previous::Unchanged {
                return Err(ProcessError::Invalid {
                    check: format!("replace: {code}"),
                });
            }
            return Err(docker_failed("replace", code.to_string()));
        }
    };
    let finish = |outcome: &str, keep: Option<&str>| {
        let environment_left = super::prune_environment_files(
            &mut Local,
            place.environment_dir,
            input.process_id,
            keep,
            converge_failed,
        )
        .is_err();
        json!({
            "container": name,
            "image": input.image,
            "previous_image": before.image,
            "outcome": outcome,
            "state": state(engine, &name),
            "environment_left": environment_left,
        })
    };
    let Some(parked) = parked else {
        return Ok(finish(
            if changes > 0 { "applied" } else { "unchanged" },
            staged.as_ref().map(|s| s.path.as_str()),
        ));
    };
    if !input.start {
        parked.commit().map_err(|c| docker_failed("commit", c))?;
        return Ok(finish("applied", staged.as_ref().map(|s| s.path.as_str())));
    }
    let parked = std::cell::Cell::new(Some(parked));
    let docker_health_window = if input
        .startup
        .as_ref()
        .is_some_and(|startup| startup.healthcheck_command.is_some())
    {
        DockerHealthWindow::StartupOverride
    } else {
        DockerHealthWindow::Standard
    };
    let mut targets: Vec<Box<dyn Checked + '_>> = vec![Box::new(Container {
        engine,
        name: name.clone(),
        health_check: input.health_check.clone(),
        previous_health_check: input.previous_health_check.clone(),
        docker_health: None,
        docker_health_window,
    })];
    let verified = check::verify(&mut targets, wait, timing, || {
        let parked = parked
            .take()
            .expect("the parked container is restored once");
        parked.restore().map_err(Revert::Failed)
    });
    match verified {
        Ok(()) => {
            if let Some(parked) = parked.take() {
                parked.commit().map_err(|c| docker_failed("commit", c))?;
            }
            Ok(finish("applied", staged.as_ref().map(|s| s.path.as_str())))
        }
        Err(Failure::RolledBack { reason }) => {
            if let Some(s) = staged {
                s.discard(place.environment_dir, input.process_id);
            }
            Err(ProcessError::UpgradeRolledBack {
                detail: format!("{reason}; {name} runs {} again", before.image),
            })
        }
        Err(
            Failure::RollbackFailed { reason, why } | Failure::RollbackUnavailable { reason, why },
        ) => {
            if let Some(s) = staged {
                s.discard(place.environment_dir, input.process_id);
            }
            Err(ProcessError::RollbackFailed {
                step: "switch-back".into(),
                output: Output {
                    exit_code: 1,
                    stdout: String::new(),
                    stderr: format!("{reason}; {why}"),
                },
            })
        }
    }
}

/// Names a docker Process for `process.start`, `stop`, `restart` and `destroy`.
#[derive(Debug, Deserialize)]
pub struct DockerTarget {
    pub process_id: u64,
    pub name: String,
    /// Always `docker`.
    pub runtime: String,
}

fn container_name(
    prefix: &str,
    process_id: u64,
    name: &str,
    runtime: &str,
) -> Result<String, ProcessError> {
    if runtime != "docker" {
        return Err(invalid("runtime"));
    }
    Ok(unit_name(prefix, process_id, name)?
        .trim_end_matches(".service")
        .to_owned())
}

pub(in crate::executor) fn runtime_state(
    prefix: &str,
    id: u64,
    name: &str,
) -> Result<Option<String>, ProcessError> {
    let name = container_name(prefix, id, name, "docker")?;
    Ok(owned(&Docker, &name, id)?.map(|container| container.status))
}

/// The Process's container name, when the node has it and it carries the Process's marks: the one container a live
/// stream of the Process may follow.
pub fn owned_container(
    engine: &dyn Engine,
    prefix: &str,
    process_id: u64,
    name: &str,
) -> Result<String, ProcessError> {
    let container = container_name(prefix, process_id, name, "docker")?;
    match owned(engine, &container, process_id)? {
        Some(_) => Ok(container),
        None => Err(ProcessError::NotFound {
            step: "logs".into(),
        }),
    }
}

fn failed_step(step: &str, code: String, fail: fn(String, Output) -> ProcessError) -> ProcessError {
    fail(
        step.into(),
        Output {
            exit_code: 1,
            stdout: String::new(),
            stderr: code,
        },
    )
}

/// `process.start`, `process.stop` and `process.restart` of a docker Process. A stop keeps the container.
pub fn control(
    engine: &dyn Engine,
    prefix: &str,
    target: &DockerTarget,
    control: Control,
) -> Result<Value, ProcessError> {
    let name = container_name(prefix, target.process_id, &target.name, &target.runtime)?;
    let (step, fail): (&str, fn(String, Output) -> ProcessError) = match control {
        Control::Start => ("start", start_failed),
        Control::Stop => ("stop", stop_failed),
        Control::Restart => ("restart", restart_failed),
    };
    if owned(engine, &name, target.process_id)?.is_none() {
        return Err(ProcessError::NotFound { step: step.into() });
    }
    engine
        .control(&name, control)
        .map_err(|code| failed_step(step, code, fail))?;
    Ok(json!({"container": name, "state": state(engine, &name)}))
}

/// `process.destroy` of a docker Process: removes its container and every container parked beside it (each carries the
/// Process's marks), running or not, and its environment file. Volumes stay, named and anonymous, as Orbit's
/// `docker container rm --force` kept them; a volume goes with its own action. Every container is checked before any is
/// removed.
pub fn destroy(
    engine: &dyn Engine,
    place: &Place<'_>,
    target: &DockerTarget,
) -> Result<Value, ProcessError> {
    let name = container_name(
        place.prefix,
        target.process_id,
        &target.name,
        &target.runtime,
    )?;
    let (had, parked_removed) = if engine.installed() {
        let had = owned(engine, &name, target.process_id)?.is_some();
        let mut doomed = engine
            .names(target.process_id)
            .map_err(|code| failed_step("list", code, remove_failed))?;
        if had && !doomed.contains(&name) {
            doomed.push(name.clone());
        }
        for container in &doomed {
            engine
                .remove(container, target.process_id)
                .map_err(|code| failed_step("remove", code, remove_failed))?;
        }
        (had, doomed.len() - usize::from(had))
    } else {
        (false, 0)
    };
    super::prune_environment_files(
        &mut Local,
        place.environment_dir,
        target.process_id,
        None,
        remove_failed,
    )?;
    Ok(json!({"container": name, "removed": had, "parked_removed": parked_removed}))
}

/// `process.logs` of a docker Process: its newest `lines` lines, newest first, each with Docker's timestamp. A line
/// longer than 256 KiB is cut there and followed by the journal's cut mark; the read stops after `max_bytes`, as a
/// unit's journal read does.
pub fn logs(
    engine: &dyn Engine,
    prefix: &str,
    input: &orbit_proto::rpc::ProcessLogs,
    max_lines: u32,
    max_bytes: usize,
) -> Result<orbit_proto::rpc::ProcessLogsReply, ProcessError> {
    if input.runtime != orbit_proto::rpc::ProcessRuntime::Docker {
        return Err(invalid("runtime"));
    }
    let name = container_name(prefix, input.process_id, &input.name, "docker")?;
    if !(1..=max_lines).contains(&input.lines) {
        return Err(invalid("the line count is 1 to 1,000"));
    }
    if owned(engine, &name, input.process_id)?.is_none() {
        return Err(ProcessError::NotFound {
            step: "logs".into(),
        });
    }
    let pieces = engine
        .logs(&name, input.lines as usize, max_bytes)
        .map_err(|code| failed_step("logs", code, logs_failed))?;
    Ok(orbit_proto::rpc::ProcessLogsReply {
        output: newest_first(pieces, max_bytes),
        unit: name,
    })
}

/// Lines newest first, each cut line followed by the cut mark under its message, stopped after `max_bytes` bytes.
fn newest_first(pieces: Vec<Piece>, max_bytes: usize) -> String {
    let mut out = String::new();
    for piece in pieces.into_iter().rev() {
        out.push_str(&piece.text);
        out.push('\n');
        if piece.cut {
            // The message starts after Docker's timestamp.
            let indent = piece.text.find(' ').map_or(0, |space| space + 1);
            out.push_str(&" ".repeat(indent));
            out.push_str(MESSAGE_CUT);
            out.push('\n');
        }
        if out.len() >= max_bytes {
            let keep = crate::executor::logs::limits::floor_char_boundary(&out, max_bytes);
            out.truncate(keep);
            break;
        }
    }
    out
}

/// Which Docker `HEALTHCHECK` deadline applies to a [`Container`].
#[derive(Clone, Copy)]
enum DockerHealthWindow {
    /// Standard 30-second Docker `HEALTHCHECK` deadline ([`check::DEFAULT_HEALTH_SECONDS`]).
    Standard,
    /// Bounded 75-second deadline for a replacement candidate with an Orbit-provided
    /// `startup.healthcheck_command` and no explicit Process `health_check`.
    StartupOverride,
}

/// A docker Process in the shared check: its replace started it, so a restart does nothing. When the container has a
/// Docker `HEALTHCHECK`, its status must read `healthy`, besides the Process's own `health_check`.
struct Container<'a> {
    engine: &'a dyn Engine,
    name: String,
    health_check: Option<HealthCheck>,
    previous_health_check: Option<HealthCheck>,
    /// Docker's health status at the last read; `None` for a container without a `HEALTHCHECK`.
    docker_health: Option<String>,
    docker_health_window: DockerHealthWindow,
}

impl Checked for Container<'_> {
    fn label(&self) -> String {
        self.name.clone()
    }
    fn restart(&mut self) -> Result<(), String> {
        Ok(())
    }
    fn read(&mut self) -> Result<Run, String> {
        match self.engine.read(&self.name)? {
            Some(f) => {
                self.docker_health = f.health;
                Ok(Run {
                    up: f.status == "running",
                    start: f.started_at,
                })
            }
            None => Err("the container is gone".into()),
        }
    }
    fn health(&mut self) -> Option<Result<(), String>> {
        if self.docker_health.is_some() {
            match self.engine.read(&self.name) {
                Ok(Some(f)) => self.docker_health = f.health,
                Ok(None) => return Some(Err("the container is gone".into())),
                Err(e) => return Some(Err(e)),
            }
            if let Some(status) = self.docker_health.as_deref().filter(|s| *s != "healthy") {
                return Some(Err(format!("Docker's health check is {status}")));
            }
        }
        match &self.health_check {
            Some(check) => Some(self.engine.health(&self.name, &check.command)),
            None => self.docker_health.as_ref().map(|_| Ok(())),
        }
    }
    fn health_within(&self) -> Duration {
        let own = self
            .health_check
            .as_ref()
            .map(|c| c.timeout_seconds.unwrap_or(check::DEFAULT_HEALTH_SECONDS));
        let docker = self.docker_health.as_ref().map(|_| {
            match (self.docker_health_window, self.health_check.is_some()) {
                (DockerHealthWindow::StartupOverride, false) => STARTUP_DOCKER_HEALTH_SECONDS,
                _ => check::DEFAULT_HEALTH_SECONDS,
            }
        });
        Duration::from_secs(own.into_iter().chain(docker).max().unwrap_or(0))
    }
    fn after_revert(&mut self) {
        self.health_check = self.previous_health_check.take();
        self.docker_health = None;
        self.docker_health_window = DockerHealthWindow::Standard;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    const OLD: &str =
        "redis@sha256:1111111111111111111111111111111111111111111111111111111111111111";
    const NEW: &str =
        "redis@sha256:2222222222222222222222222222222222222222222222222222222222222222";

    #[derive(Default)]
    struct Counted(Cell<Duration>);
    impl Wait for Counted {
        fn elapsed(&self) -> Duration {
            self.0.get()
        }
        fn sleep(&self, time: Duration) {
            self.0.set(self.0.get() + time);
        }
    }

    /// One container whose image crashes, restarting, when it is in `broken`.
    #[derive(Default)]
    struct World {
        container: RefCell<Option<Found>>,
        parked: RefCell<Option<Found>>,
        broken: RefCell<Vec<String>>,
        /// Images whose container exits before the replace reads it back: the replace restores the previous one.
        refused: RefCell<Vec<String>>,
        uninstalled: bool,
        read_error: Cell<Option<&'static str>>,
        pull_error: Cell<Option<&'static str>>,
        check_error: Cell<Option<&'static str>>,
        reads: Cell<u32>,
        lists: Cell<u32>,
        log: RefCell<Vec<String>>,
        /// Docker's `HEALTHCHECK` status of the container, read by read.
        health: RefCell<Vec<&'static str>>,
        /// Docker's `HEALTHCHECK` status applied to the restored container after `restore`.
        restored_health: RefCell<Vec<&'static str>>,
        /// Optional fake clock paired with `healthy_at` for deterministic time-based `HEALTHCHECK` tests.
        clock: RefCell<Option<Rc<Counted>>>,
        /// When set with `clock`, `read` reports `"starting"` until `elapsed >= healthy_at`, then `"healthy"`.
        healthy_at: Cell<Option<Duration>>,
        /// Containers parked beside the Process's own, with its marks.
        stray: RefCell<Vec<String>>,
        /// The container's `orbit.process.spec` label, mirroring `orbit_docker::drift`'s label comparison.
        spec: RefCell<Option<String>>,
        parked_spec: RefCell<Option<String>>,
        /// The container's `Cmd` override, and the parked one's.
        command: RefCell<Option<Vec<String>>>,
        parked_command: RefCell<Option<Vec<String>>>,
        /// The container's output, oldest first.
        output: RefCell<Vec<Piece>>,
        /// Health check commands that fail when run (`command[0]` matches).
        failing_health: RefCell<Vec<String>>,
        /// Health check commands run, with the container image active when each ran.
        health_runs: RefCell<Vec<(String, Vec<String>)>>,
        /// The code `orbit-docker` refuses the next request with, before any change.
        candidate_error: std::cell::Cell<Option<&'static str>>,
        refuse_with: RefCell<Option<&'static str>>,
        /// The status the previous container reads after a `refused` replace put it back.
        restored_as: RefCell<Option<&'static str>>,
    }

    struct Fake(Rc<World>);

    struct Park(Rc<World>);
    impl Parked for Park {
        fn commit(self: Box<Self>) -> Result<(), String> {
            self.0.log.borrow_mut().push("commit".into());
            *self.0.parked.borrow_mut() = None;
            *self.0.parked_spec.borrow_mut() = None;
            Ok(())
        }
        fn restore(self: Box<Self>) -> Result<(), String> {
            self.0.log.borrow_mut().push("restore".into());
            // The restored container uses `restored_health` (empty by default: no `HEALTHCHECK`).
            self.0.healthy_at.set(None);
            *self.0.health.borrow_mut() = self.0.restored_health.borrow().clone();
            let back = self.0.parked.borrow_mut().take();
            *self.0.container.borrow_mut() = back;
            let back_spec = self.0.parked_spec.borrow_mut().take();
            *self.0.spec.borrow_mut() = back_spec;
            let back_command = self.0.parked_command.borrow_mut().take();
            *self.0.command.borrow_mut() = back_command;
            Ok(())
        }
    }

    impl Engine for Fake {
        fn installed(&self) -> bool {
            !self.0.uninstalled
        }

        fn read(&self, _: &str) -> Result<Option<Found>, String> {
            let w = &self.0;
            w.reads.set(w.reads.get() + 1);
            if let Some(code) = w.read_error.get() {
                return Err(code.into());
            }
            let mut found = w.container.borrow().clone();
            if let Some(f) = &mut found
                && w.broken.borrow().contains(&f.image)
            {
                f.started_at = w.reads.get().to_string();
            }
            if let Some(f) = &mut found {
                if let (Some(at), Some(clock)) = (w.healthy_at.get(), w.clock.borrow().as_ref()) {
                    f.health = Some(
                        if clock.elapsed() >= at {
                            "healthy"
                        } else {
                            "starting"
                        }
                        .to_owned(),
                    );
                } else {
                    let mut health = w.health.borrow_mut();
                    f.health = match health.len() {
                        0 => None,
                        1 => Some(health[0].to_owned()),
                        _ => Some(health.remove(0).to_owned()),
                    };
                }
            }
            Ok(found)
        }
        fn pull(&self, repository: &str, digest: &str) -> Result<(), String> {
            self.0
                .log
                .borrow_mut()
                .push(format!("pull {repository}@{digest}"));
            self.0
                .pull_error
                .get()
                .map_or(Ok(()), |code| Err(code.into()))
        }
        fn check(&self, order: &Order, command: &[String]) -> Result<(), String> {
            self.0.log.borrow_mut().push(format!(
                "check {} with {}",
                order.spec.files.values().cloned().collect::<String>(),
                command.join(" "),
            ));
            self.0
                .check_error
                .get()
                .map_or(Ok(()), |code| Err(code.into()))
        }
        fn apply(
            &self,
            order: Order,
        ) -> Result<(u32, Option<Box<dyn Parked>>), orbit_docker::Failure> {
            let image = order.spec.image.clone();
            let w = &self.0;
            if let Some(code) = *w.refuse_with.borrow() {
                return Err(orbit_docker::Failure::new(code));
            }
            if w.refused.borrow().contains(&image) {
                if let (Some(status), Some(c)) =
                    (*w.restored_as.borrow(), w.container.borrow_mut().as_mut())
                {
                    c.status = status.into();
                }
                return Err(orbit_docker::Failure {
                    previous: orbit_docker::Previous::Restored,
                    ..orbit_docker::Failure::new(
                        w.candidate_error.get().unwrap_or(READBACK_MISMATCH),
                    )
                });
            }
            w.log
                .borrow_mut()
                .push(format!("restart {}", order.spec.restart.as_str()));
            let now = Found {
                image: image.clone(),
                status: if order.state == engine::State::Running {
                    "running"
                } else {
                    "exited"
                }
                .into(),
                started_at: "t".into(),
                owner: order.spec.labels.get(PROCESS_ID).cloned(),
                health: None,
            };
            let spec = order.spec.labels.get(SPEC).cloned();
            let before = w.container.borrow_mut().replace(now);
            let before_spec = std::mem::replace(&mut *w.spec.borrow_mut(), spec.clone());
            let before_command = w.command.replace(order.spec.command);
            match before {
                Some(b) if b.image == image && before_spec == spec => Ok((0, None)),
                Some(b) => {
                    *w.parked.borrow_mut() = Some(b);
                    *w.parked_spec.borrow_mut() = before_spec;
                    *w.parked_command.borrow_mut() = before_command;
                    Ok((1, Some(Box::new(Park(w.clone())))))
                }
                None => Ok((1, None)),
            }
        }
        fn health(&self, _: &str, command: &[String]) -> Result<(), String> {
            let image = self
                .0
                .container
                .borrow()
                .as_ref()
                .map(|c| c.image.clone())
                .unwrap_or_default();
            self.0
                .health_runs
                .borrow_mut()
                .push((image, command.to_vec()));
            if command
                .first()
                .is_some_and(|c| self.0.failing_health.borrow().contains(c))
            {
                Err("exit 1".into())
            } else {
                Ok(())
            }
        }
        fn control(&self, name: &str, control: Control) -> Result<(), String> {
            self.0.log.borrow_mut().push(format!("{control:?} {name}"));
            let mut container = self.0.container.borrow_mut();
            let found = container.as_mut().ok_or("docker.container_missing")?;
            found.status = if control == Control::Stop {
                "exited"
            } else {
                "running"
            }
            .into();
            if control != Control::Stop {
                found.started_at.push('+');
            }
            Ok(())
        }
        fn remove(&self, name: &str, _process_id: u64) -> Result<(), String> {
            self.0.log.borrow_mut().push(format!("remove {name}"));
            if name == "orbit-process-7-redis" {
                *self.0.container.borrow_mut() = None;
            }
            self.0.stray.borrow_mut().retain(|s| s != name);
            Ok(())
        }
        fn names(&self, _: u64) -> Result<Vec<String>, String> {
            self.0.lists.set(self.0.lists.get() + 1);
            let mut names = self.0.stray.borrow().clone();
            if self
                .0
                .container
                .borrow()
                .as_ref()
                .is_some_and(|c| c.owner.is_some())
            {
                names.push("orbit-process-7-redis".into());
            }
            Ok(names)
        }
        fn logs(&self, _: &str, lines: usize, _: usize) -> Result<Vec<Piece>, String> {
            let output = self.0.output.borrow();
            Ok(output[output.len().saturating_sub(lines)..].to_vec())
        }
    }

    #[test]
    fn old_agents_refuse_confined_ownership_and_old_orders_cannot_remove_confinement() {
        let mut input = input(OLD);
        let old_owner = labels(input.process_id, "process");
        let owner = input.process_id.to_string();
        input.egress = Some(vec![]);
        input.runtime = orbit_proto::docker::CONFINED_RUNTIME.into();
        let spec = order(&input, "test", false, "orbit").unwrap().spec;
        let found = orbit_docker::ContainerMeta {
            labels: spec.labels,
            ..Default::default()
        };
        assert!(!engine::owns(&found, &old_owner));
        assert_eq!(process_owner(&found), Some(owner.as_str()));
        assert_eq!(
            check_replacement(&found, &owner, false).unwrap_err().code,
            "docker.egress_required"
        );
        assert!(check_replacement(&found, &owner, true).is_ok());
    }

    fn input(image: &str) -> DockerInput {
        serde_json::from_value(json!({
            "process_id": 7, "name": "redis", "runtime": "docker", "image": image,
            "environment": {"REDIS_PASSWORD": "hunter22"}, "start": true,
            "health_check": {"command": ["redis-cli", "ping"]}
        }))
        .unwrap()
    }

    fn place(dir: &Path) -> (String, String) {
        ("orbit".into(), dir.display().to_string())
    }

    #[test]
    fn a_new_image_that_runs_replaces_the_container_and_drops_the_old_one() {
        let dir = std::env::temp_dir().join(format!("orbit-docker-{}", uuid::Uuid::new_v4()));
        let (prefix, env) = place(&dir);
        let place = Place {
            prefix: &prefix,
            environment_dir: &env,
            on_demand: false,
        };
        let world = Rc::new(World::default());
        let engine = Fake(world.clone());
        let out = create(&engine, &place, &input(OLD)).unwrap();
        assert_eq!(out["container"], "orbit-process-7-redis");
        let files = env_files(&dir, 7);
        assert_eq!(files.len(), 1, "{files:?}");
        let file = &files[0];
        assert!(file.starts_with(dir.join("7")), "{file:?}");
        assert_eq!(
            std::fs::read_to_string(file).unwrap(),
            "# Orbit Process 7\nREDIS_PASSWORD=hunter22\n"
        );
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            std::fs::metadata(file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(dir.join("7"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o700
        );

        let out = update(
            &engine,
            &place,
            &input(NEW),
            &Counted::default(),
            Timing::DEFAULT,
        )
        .unwrap();
        assert_eq!(
            (out["outcome"].as_str(), out["previous_image"].as_str()),
            (Some("applied"), Some(OLD))
        );
        assert_eq!(world.container.borrow().as_ref().unwrap().image, NEW);
        assert!(world.log.borrow().ends_with(&["commit".to_string()]));

        let out = update(
            &engine,
            &place,
            &input(NEW),
            &Counted::default(),
            Timing::DEFAULT,
        )
        .unwrap();
        assert_eq!(out["outcome"], "unchanged");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_new_container_that_never_gets_ready_is_removed_with_its_environment_file() {
        let dir = std::env::temp_dir().join(format!("orbit-docker-{}", uuid::Uuid::new_v4()));
        let (prefix, env) = place(&dir);
        let place = Place {
            prefix: &prefix,
            environment_dir: &env,
            on_demand: false,
        };
        let world = Rc::new(World::default());
        let engine = Fake(world.clone());
        world.failing_health.borrow_mut().push("redis-cli".into());
        let mut unready = input(OLD);
        unready.startup = Some(orbit_proto::docker::DockerStartup {
            command: None,
            files: BTreeMap::new(),
            host_network: false,
            host_inspection: None,
            healthcheck_command: None,
            check_command: None,
        });
        unready.health_check = Some(
            serde_json::from_value(json!({
                "command": ["redis-cli", "ping"], "timeout_seconds": 1
            }))
            .unwrap(),
        );
        let error = create(&engine, &place, &unready).unwrap_err();
        assert!(error.to_string().contains("readiness"), "{error}");
        assert!(world.container.borrow().is_none());
        assert!(
            world
                .log
                .borrow()
                .contains(&"remove orbit-process-7-redis".to_string())
        );
        assert!(env_files(&dir, 7).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_image_that_keeps_restarting_switches_back_to_the_previous_container() {
        let dir = std::env::temp_dir().join(format!("orbit-docker-{}", uuid::Uuid::new_v4()));
        let (prefix, env) = place(&dir);
        let place = Place {
            prefix: &prefix,
            environment_dir: &env,
            on_demand: false,
        };
        let world = Rc::new(World::default());
        let engine = Fake(world.clone());
        create(&engine, &place, &input(OLD)).unwrap();
        world.broken.borrow_mut().push(NEW.into());
        let error = update(
            &engine,
            &place,
            &input(NEW),
            &Counted::default(),
            Timing::DEFAULT,
        )
        .unwrap_err();
        assert_eq!(error.code(), "process.upgrade_rolled_back", "{error}");
        assert!(
            error.to_string().contains("stopped or restarted"),
            "{error}"
        );
        assert_eq!(world.container.borrow().as_ref().unwrap().image, OLD);
        assert!(world.log.borrow().ends_with(&["restore".to_string()]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The replace stops a crash-looping or paused container before it parks it, and puts it back started (or stopped)
    /// when the replacement fails its read-back. It then reads as the replace's own rule expects, not as before: a
    /// crash-looper runs, a paused one has exited. That is a rollback; a running one that comes back exited is not.
    #[test]
    fn a_restored_crash_looping_or_paused_container_is_a_rollback() {
        let dir = std::env::temp_dir().join(format!("orbit-docker-{}", uuid::Uuid::new_v4()));
        let (prefix, env) = place(&dir);
        let place = Place {
            prefix: &prefix,
            environment_dir: &env,
            on_demand: false,
        };
        for (before, restored, code) in [
            ("restarting", "running", "process.upgrade_rolled_back"),
            ("restarting", "restarting", "process.upgrade_rolled_back"),
            ("paused", "exited", "process.upgrade_rolled_back"),
            ("running", "exited", "process.rollback_failed"),
        ] {
            let world = Rc::new(World::default());
            let engine = Fake(world.clone());
            create(&engine, &place, &input(OLD)).unwrap();
            world.container.borrow_mut().as_mut().unwrap().status = before.into();
            world.refused.borrow_mut().push(NEW.into());
            *world.restored_as.borrow_mut() = Some(restored);
            let error = update(
                &engine,
                &place,
                &input(NEW),
                &Counted::default(),
                Timing::DEFAULT,
            )
            .unwrap_err();
            assert_eq!(error.code(), code, "{before} -> {restored}: {error}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_replacement_that_exits_before_its_read_back_is_a_rollback() {
        let dir = std::env::temp_dir().join(format!("orbit-docker-{}", uuid::Uuid::new_v4()));
        let (prefix, env) = place(&dir);
        let place = Place {
            prefix: &prefix,
            environment_dir: &env,
            on_demand: false,
        };
        let world = Rc::new(World::default());
        let engine = Fake(world.clone());
        create(&engine, &place, &input(OLD)).unwrap();
        world.refused.borrow_mut().push(NEW.into());
        let error = update(
            &engine,
            &place,
            &input(NEW),
            &Counted::default(),
            Timing::DEFAULT,
        )
        .unwrap_err();
        assert_eq!(error.code(), "process.upgrade_rolled_back", "{error}");
        assert!(
            error.to_string().contains("docker.readback_mismatch"),
            "{error}"
        );

        world.candidate_error.set(Some("docker.port_in_use"));
        let error = update(
            &engine,
            &place,
            &input(NEW),
            &Counted::default(),
            Timing::DEFAULT,
        )
        .unwrap_err();
        assert_eq!(error.code(), "process.upgrade_rolled_back");
        assert!(error.to_string().contains("docker.port_in_use"));

        // Without a container there is nothing to update.
        *world.container.borrow_mut() = None;
        let error = update(
            &engine,
            &place,
            &input(NEW),
            &Counted::default(),
            Timing::DEFAULT,
        )
        .unwrap_err();
        assert_eq!(error.code(), "process.not_found");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A request `orbit-docker` refuses before it touches the container is `process.invalid`, and the Process's own
    /// container runs as before.
    #[test]
    fn an_update_docker_refuses_up_front_is_invalid_and_keeps_the_container() {
        let dir = std::env::temp_dir().join(format!("orbit-docker-{}", uuid::Uuid::new_v4()));
        let (prefix, env) = place(&dir);
        let place = Place {
            prefix: &prefix,
            environment_dir: &env,
            on_demand: false,
        };
        let world = Rc::new(World::default());
        let engine = Fake(world.clone());
        create(&engine, &place, &input(OLD)).unwrap();
        for code in ["docker.mount_invalid", "docker.input_invalid"] {
            *world.refuse_with.borrow_mut() = Some(code);
            let error = update(
                &engine,
                &place,
                &input(NEW),
                &Counted::default(),
                Timing::DEFAULT,
            )
            .unwrap_err();
            assert_eq!(error.code(), "process.invalid", "{error}");
            assert!(error.to_string().contains(code), "{error}");
            let running = world.container.borrow().clone().unwrap();
            assert_eq!(
                (running.image.as_str(), running.status.as_str()),
                (OLD, "running")
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Docker does not answer, or the image does not come: the container was not touched, and the error says so.
    #[test]
    fn an_update_that_fails_before_the_replace_leaves_the_container_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let place = Place {
            prefix: "orbit",
            environment_dir: dir.path().to_str().unwrap(),
            on_demand: false,
        };
        let world = Rc::new(World::default());
        let engine = Fake(world.clone());
        create(&engine, &place, &input(OLD)).unwrap();
        let files = env_files(dir.path(), 7);
        for (read, pull, step) in [
            (Some("docker.engine_failed"), None, "read"),
            (None, Some("docker.pull_failed"), "pull"),
        ] {
            world.read_error.set(read);
            world.pull_error.set(pull);
            let error = update(
                &engine,
                &place,
                &input(NEW),
                &Counted::default(),
                Timing::DEFAULT,
            )
            .unwrap_err();
            assert_eq!(error.code(), "process.invalid", "{error}");
            let why = format!("{step}: {}", read.or(pull).unwrap());
            assert!(error.to_string().contains(&why), "{error}");
            let container = world.container.borrow().clone().unwrap();
            assert_eq!(
                (container.image.as_str(), container.status.as_str()),
                (OLD, "running")
            );
            assert_eq!(env_files(dir.path(), 7), files);
        }
    }

    /// A configuration that its own program refuses never gets near the container that runs.
    #[test]
    fn files_are_checked_before_the_running_container_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let place = Place {
            prefix: "orbit",
            environment_dir: dir.path().to_str().unwrap(),
            on_demand: false,
        };
        let with = |config: &str| {
            let mut input = input(OLD);
            input.startup = Some(orbit_proto::docker::DockerStartup {
                command: None,
                files: BTreeMap::from([("/etc/app.yml".into(), config.into())]),
                host_network: true,
                host_inspection: None,
                healthcheck_command: None,
                check_command: Some(vec!["/bin/tool".into(), "check".into()]),
            });
            input
        };
        let world = Rc::new(World::default());
        let engine = Fake(world.clone());
        create(&engine, &place, &with("first")).unwrap();
        let running = world.spec.borrow().clone();
        let update_to = |config| {
            world.log.borrow_mut().clear();
            update(
                &engine,
                &place,
                &with(config),
                &Counted::default(),
                Timing::DEFAULT,
            )
        };

        world.check_error.set(Some("docker.check_failed"));
        let error = update_to("second").unwrap_err();
        assert_eq!(error.code(), "process.invalid", "{error}");
        assert!(error.to_string().contains("check: docker.check_failed"));
        let log = world.log.borrow().clone();
        assert_eq!(log.last().unwrap(), "check second with /bin/tool check");
        assert_eq!(log.len(), 2, "only the pull and the check: {log:?}");
        assert_eq!(*world.spec.borrow(), running);
        assert_eq!(world.container.borrow().as_ref().unwrap().status, "running");

        // A stopped one is checked and replaced too. It stays stopped, and a start runs the new files.
        let target = target("docker");
        control(&engine, "orbit", &target, Control::Stop).unwrap();
        let update_stopped = |config| {
            let input = DockerInput {
                start: false,
                ..with(config)
            };
            update(
                &engine,
                &place,
                &input,
                &Counted::default(),
                Timing::DEFAULT,
            )
        };
        assert_eq!(
            update_stopped("second").unwrap_err().code(),
            "process.invalid"
        );
        assert_eq!(*world.spec.borrow(), running);
        world.check_error.set(None);
        assert_eq!(update_stopped("stopped").unwrap()["state"], "exited");
        assert_ne!(*world.spec.borrow(), running);
        let staged = world.spec.borrow().clone();
        control(&engine, "orbit", &target, Control::Start).unwrap();
        assert_eq!(*world.spec.borrow(), staged);

        assert_eq!(update_to("second").unwrap()["outcome"], "applied");
        assert_ne!(*world.spec.borrow(), running);
        assert_eq!(update_to("second").unwrap()["outcome"], "unchanged");
    }

    #[test]
    fn a_container_of_another_owner_or_no_container_is_refused() {
        let dir = std::env::temp_dir().join(format!("orbit-docker-{}", uuid::Uuid::new_v4()));
        let (prefix, env) = place(&dir);
        let place = Place {
            prefix: &prefix,
            environment_dir: &env,
            on_demand: false,
        };
        let world = Rc::new(World::default());
        let engine = Fake(world.clone());
        let error = update(
            &engine,
            &place,
            &input(NEW),
            &Counted::default(),
            Timing::DEFAULT,
        )
        .unwrap_err();
        assert_eq!(error.code(), "process.not_found");
        *world.container.borrow_mut() = Some(Found {
            image: OLD.into(),
            status: "running".into(),
            started_at: "t".into(),
            owner: None,
            health: None,
        });
        let error = create(&engine, &place, &input(NEW)).unwrap_err();
        assert_eq!(error.code(), "process.name_collision");
        assert_eq!(world.container.borrow().as_ref().unwrap().image, OLD);

        let mut tagged = input(NEW);
        tagged.image = "redis:7".into();
        assert_eq!(
            create(&engine, &place, &tagged).unwrap_err().code(),
            "process.invalid"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn scratch() -> (std::path::PathBuf, String, String) {
        let dir = std::env::temp_dir().join(format!("orbit-docker-{}", uuid::Uuid::new_v4()));
        let (prefix, env) = place(&dir);
        (dir, prefix, env)
    }

    fn target(runtime: &str) -> DockerTarget {
        serde_json::from_value(json!({"process_id": 7, "name": "redis", "runtime": runtime}))
            .unwrap()
    }

    #[test]
    fn start_stop_and_restart_act_on_the_owned_container_and_a_stop_keeps_it() {
        let (dir, prefix, env) = scratch();
        let place = Place {
            prefix: &prefix,
            environment_dir: &env,
            on_demand: false,
        };
        let world = Rc::new(World::default());
        let engine = Fake(world.clone());
        assert_eq!(
            control(&engine, &prefix, &target("docker"), Control::Start)
                .unwrap_err()
                .code(),
            "process.not_found"
        );
        create(&engine, &place, &input(OLD)).unwrap();
        let out = control(&engine, &prefix, &target("docker"), Control::Stop).unwrap();
        assert_eq!(
            out,
            json!({"container": "orbit-process-7-redis", "state": "exited"})
        );
        assert!(
            world.container.borrow().is_some(),
            "a stop keeps the container"
        );
        let out = control(&engine, &prefix, &target("docker"), Control::Start).unwrap();
        assert_eq!(out["state"], "running");
        control(&engine, &prefix, &target("docker"), Control::Restart).unwrap();
        assert!(world.log.borrow().ends_with(&[
            "Stop orbit-process-7-redis".to_string(),
            "Start orbit-process-7-redis".to_string(),
            "Restart orbit-process-7-redis".to_string(),
        ]));
        assert_eq!(
            control(&engine, &prefix, &target("systemd"), Control::Start)
                .unwrap_err()
                .code(),
            "process.invalid"
        );
        // Another owner's container of that name is never touched.
        world.container.borrow_mut().as_mut().unwrap().owner = Some("8".into());
        assert_eq!(
            control(&engine, &prefix, &target("docker"), Control::Stop)
                .unwrap_err()
                .code(),
            "process.name_collision"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn destroy_without_docker_prunes_environment_without_contacting_the_engine() {
        let dir = tempfile::tempdir().unwrap();
        let place = Place {
            prefix: "orbit",
            environment_dir: dir.path().to_str().unwrap(),
            on_demand: false,
        };
        let staged = stage_environment(&input(OLD), &place).unwrap().unwrap();
        let world = Rc::new(World {
            uninstalled: true,
            read_error: Cell::new(Some("docker.engine_failed")),
            ..World::default()
        });
        let engine = Fake(world.clone());

        assert_eq!(
            destroy(&engine, &place, &target("systemd"))
                .unwrap_err()
                .code(),
            "process.invalid"
        );
        assert!(Path::new(&staged.path).exists());
        assert_eq!(
            destroy(&engine, &place, &target("docker")).unwrap(),
            json!({"container": "orbit-process-7-redis", "removed": false, "parked_removed": 0})
        );
        assert_eq!(world.reads.get(), 0);
        assert_eq!(world.lists.get(), 0);
        assert!(world.log.borrow().is_empty());
        assert!(!dir.path().join("7").exists());
    }

    #[test]
    fn destroy_with_docker_installed_propagates_a_daemon_read_failure() {
        let dir = tempfile::tempdir().unwrap();
        let place = Place {
            prefix: "orbit",
            environment_dir: dir.path().to_str().unwrap(),
            on_demand: false,
        };
        let staged = stage_environment(&input(OLD), &place).unwrap().unwrap();
        let world = Rc::new(World {
            read_error: Cell::new(Some("docker.engine_failed")),
            ..World::default()
        });
        let engine = Fake(world.clone());

        let error = destroy(&engine, &place, &target("docker")).unwrap_err();
        assert_eq!(error.code(), "process.converge_failed");
        assert!(
            error
                .to_string()
                .ends_with("(step read, exit 1): docker.engine_failed"),
            "{error}"
        );
        assert_eq!(world.reads.get(), 1);
        assert_eq!(world.lists.get(), 0);
        assert!(world.log.borrow().is_empty());
        assert!(Path::new(&staged.path).exists());
    }

    #[test]
    fn docker_installation_is_detected_from_any_standard_path() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert!(!docker_installed_in(root));

        let socket = root.join("var/run/docker.sock");
        std::fs::create_dir_all(socket.parent().unwrap()).unwrap();
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        assert!(docker_installed_in(root));
        drop(listener);
        std::fs::remove_file(socket).unwrap();

        let data = root.join("var/lib/docker");
        std::fs::create_dir_all(&data).unwrap();
        assert!(docker_installed_in(root));
        std::fs::remove_dir(data).unwrap();

        for path in ["usr/bin", "usr/local/bin", "sbin", "usr/sbin"] {
            let bin = root.join(path);
            std::fs::create_dir_all(&bin).unwrap();
            let dockerd = bin.join("dockerd");
            std::fs::write(&dockerd, "").unwrap();
            assert!(docker_installed_in(root), "{}", dockerd.display());
            std::fs::remove_file(dockerd).unwrap();
        }
        assert!(!docker_installed_in(root));
    }

    #[test]
    fn destroy_removes_the_container_its_parked_ones_and_its_environment_file() {
        let (dir, prefix, env) = scratch();
        let place = Place {
            prefix: &prefix,
            environment_dir: &env,
            on_demand: false,
        };
        let world = Rc::new(World::default());
        let engine = Fake(world.clone());
        create(&engine, &place, &input(OLD)).unwrap();
        world.stray.borrow_mut().push("b0123abc".into());
        let out = destroy(&engine, &place, &target("docker")).unwrap();
        assert_eq!(
            out,
            json!({"container": "orbit-process-7-redis", "removed": true, "parked_removed": 1})
        );
        assert!(world.container.borrow().is_none());
        assert!(world.stray.borrow().is_empty());
        assert!(env_files(&dir, 7).is_empty());
        assert!(!dir.join("7").exists());
        // A repeat finds nothing and changes nothing.
        let out = destroy(&engine, &place, &target("docker")).unwrap();
        assert_eq!(out["removed"], false);
        // A container of that name with another owner stops the destroy before anything goes.
        *world.container.borrow_mut() = Some(Found {
            image: OLD.into(),
            status: "running".into(),
            started_at: "t".into(),
            owner: None,
            health: None,
        });
        assert_eq!(
            destroy(&engine, &place, &target("docker"))
                .unwrap_err()
                .code(),
            "process.name_collision"
        );
        assert!(world.container.borrow().is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn logs_are_newest_first_with_the_journal_cut_mark_and_stop_at_the_byte_limit() {
        let (dir, prefix, env) = scratch();
        let place = Place {
            prefix: &prefix,
            environment_dir: &env,
            on_demand: false,
        };
        let world = Rc::new(World::default());
        let engine = Fake(world.clone());
        let read = |lines| orbit_proto::rpc::ProcessLogs {
            process_id: 7,
            name: "redis".into(),
            instance_id: None,
            production: false,
            runtime: orbit_proto::rpc::ProcessRuntime::Docker,
            lines,
        };
        assert_eq!(
            logs(&engine, &prefix, &read(5), 1000, 1 << 20)
                .unwrap_err()
                .code(),
            "process.not_found"
        );
        create(&engine, &place, &input(OLD)).unwrap();
        *world.output.borrow_mut() = vec![
            Piece {
                text: "2026-12-07T10:00:01Z one".into(),
                cut: false,
            },
            Piece {
                text: "2026-12-07T10:00:02Z long".into(),
                cut: true,
            },
            Piece {
                text: "2026-12-07T10:00:03Z three".into(),
                cut: false,
            },
        ];
        let out = logs(&engine, &prefix, &read(2), 1000, 1 << 20).unwrap();
        assert_eq!(
            out.output,
            format!(
                "2026-12-07T10:00:03Z three\n2026-12-07T10:00:02Z long\n{}{MESSAGE_CUT}\n",
                " ".repeat(21)
            )
        );
        let out = logs(&engine, &prefix, &read(3), 1000, 30).unwrap();
        assert_eq!(out.output, "2026-12-07T10:00:03Z three\n202");
        for bad in [0, 1001] {
            assert_eq!(
                logs(&engine, &prefix, &read(bad), 1000, 1 << 20)
                    .unwrap_err()
                    .code(),
                "process.invalid"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn always_becomes_unless_stopped_on_an_app_dev_node() {
        let (dir, prefix, env) = scratch();
        let world = Rc::new(World::default());
        let engine = Fake(world.clone());
        let mut always = input(OLD);
        always.restart_policy = Some("always".into());
        let dev = Place {
            prefix: &prefix,
            environment_dir: &env,
            on_demand: true,
        };
        create(&engine, &dev, &always).unwrap();
        *world.container.borrow_mut() = None;
        let node = Place {
            prefix: &prefix,
            environment_dir: &env,
            on_demand: false,
        };
        create(&engine, &node, &always).unwrap();
        let restarts: Vec<String> = world
            .log
            .borrow()
            .iter()
            .filter(|l| l.starts_with("restart "))
            .cloned()
            .collect();
        assert_eq!(restarts, ["restart unless-stopped", "restart always"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn removing_or_clearing_env_changes_the_spec_label_and_recreates_the_container() {
        let mut with_two = input(OLD);
        with_two
            .environment
            .insert("EXTRA".into(), "secret2".into());
        let with_one = input(OLD);
        let mut cleared = input(OLD);
        cleared.environment.clear();

        let o_two = order(&with_two, "orbit-process-7-redis", false, "orbit").unwrap();
        let o_one = order(&with_one, "orbit-process-7-redis", false, "orbit").unwrap();
        let o_cleared = order(&cleared, "orbit-process-7-redis", false, "orbit").unwrap();
        let o_two_again = order(&with_two, "orbit-process-7-redis", false, "orbit").unwrap();

        let spec = |o: &Order| o.spec.labels[SPEC].clone();
        assert_eq!(spec(&o_two).len(), 64);
        assert_eq!(spec(&o_two), spec(&o_two_again));
        assert_ne!(
            spec(&o_two),
            spec(&o_one),
            "removing an env var must change the spec hash"
        );
        assert_ne!(
            spec(&o_one),
            spec(&o_cleared),
            "clearing all env vars must change the spec hash"
        );

        // Through update: removing one env var and clearing all env vars both recreate the container.
        let (dir, prefix, env) = scratch();
        let place = Place {
            prefix: &prefix,
            environment_dir: &env,
            on_demand: false,
        };
        let world = Rc::new(World::default());
        let engine = Fake(world.clone());
        create(&engine, &place, &with_two).unwrap();
        let out = update(
            &engine,
            &place,
            &with_one,
            &Counted::default(),
            Timing::DEFAULT,
        )
        .unwrap();
        assert_eq!(out["outcome"], "applied");
        assert!(world.log.borrow().ends_with(&["commit".to_string()]));

        let out = update(
            &engine,
            &place,
            &cleared,
            &Counted::default(),
            Timing::DEFAULT,
        )
        .unwrap();
        assert_eq!(out["outcome"], "applied");
        assert!(env_files(&dir, 7).is_empty());
        assert!(!dir.join("7").exists());

        let out = update(
            &engine,
            &place,
            &cleared,
            &Counted::default(),
            Timing::DEFAULT,
        )
        .unwrap();
        assert_eq!(out["outcome"], "unchanged");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_command_must_be_literal_argv_and_never_sits_beside_a_startup() {
        let with = |command: Value| {
            let mut params = json!({
                "process_id": 7, "name": "redis", "runtime": "docker", "image": OLD, "start": true
            });
            params["command"] = command;
            serde_json::from_value::<DockerInput>(params).unwrap()
        };
        for good in [
            json!(["serve"]),
            json!(["bin/x", "", "--flag"]),
            json!(null),
        ] {
            assert!(with(good.clone()).validate().is_ok(), "{good}");
        }
        for bad in [json!([]), json!([""]), json!(["serve", "a\nb"])] {
            assert_eq!(
                with(bad.clone()).validate().unwrap_err().code(),
                "process.invalid",
                "{bad}"
            );
        }
        let mut managed = with(json!(["serve"]));
        managed.startup = Some(orbit_proto::docker::DockerStartup {
            command: None,
            files: BTreeMap::new(),
            host_network: false,
            host_inspection: None,
            healthcheck_command: None,
            check_command: None,
        });
        assert_eq!(managed.validate().unwrap_err().code(), "process.invalid");
        managed.command = None;
        assert!(managed.validate().is_ok());
    }

    #[test]
    fn a_command_recreates_the_container_only_when_it_changes_and_comes_back_on_rollback() {
        let plain = input(OLD);
        // The hash of this spec from before `command` existed: such a container must not be recreated. serde_json sorts
        // the keys, unless another crate of the same build turns on its `preserve_order`, as the Hub's do. A container
        // carries the hash of the build that made it.
        let sorts = json!({"b": 0, "a": 0}).to_string().starts_with(r#"{"a""#);
        let before = if sorts {
            "c74324997c4844970d1c547329acdf8a06c1790c66445ee2a271a169265fa7ca"
        } else {
            "1d75b1cab29bd9af981d899afcca8730895e0abc72ed31d5699cb4b640a92f86"
        };
        assert_eq!(spec_hash(&plain, "unless-stopped"), before);
        let with = |command: &[&str]| {
            let mut input = input(OLD);
            input.command = Some(command.iter().map(|arg| (*arg).to_owned()).collect());
            input
        };
        let ordered = order(&with(&["serve", "$X; `id`"]), "test", false, "orbit").unwrap();
        assert_eq!(
            ordered.spec.command.as_deref(),
            Some(["serve".to_owned(), "$X; `id`".to_owned()].as_slice())
        );
        assert_eq!(ordered.spec.entrypoint, None);

        let (dir, prefix, env) = scratch();
        let place = Place {
            prefix: &prefix,
            environment_dir: &env,
            on_demand: false,
        };
        let world = Rc::new(World::default());
        let engine = Fake(world.clone());
        let change = |next: &DockerInput| {
            update(&engine, &place, next, &Counted::default(), Timing::DEFAULT)
        };
        create(&engine, &place, &plain).unwrap();
        assert_eq!(world.spec.borrow().as_deref(), Some(before));
        // The default restart policy, spelled out, is the same container.
        let mut spelled_out = input(OLD);
        spelled_out.restart_policy = Some("unless-stopped".into());
        assert_eq!(change(&spelled_out).unwrap()["outcome"], "unchanged");
        for (next, outcome) in [
            (with(&["serve"]), "applied"),
            (with(&["serve"]), "unchanged"),
            (with(&["serve", "--debug"]), "applied"),
        ] {
            assert_eq!(
                change(&next).unwrap()["outcome"],
                outcome,
                "{:?}",
                next.command
            );
            assert_eq!(*world.command.borrow(), next.command);
        }
        control(&engine, &prefix, &target("docker"), Control::Restart).unwrap();
        assert_eq!(
            change(&with(&["serve", "--debug"])).unwrap()["outcome"],
            "unchanged"
        );

        // A command that fails its check goes, and the previous container is back with its own.
        world.failing_health.borrow_mut().push("redis-cli".into());
        let error = change(&with(&["wrong"])).unwrap_err();
        assert_eq!(error.code(), "process.upgrade_rolled_back", "{error}");
        assert_eq!(*world.command.borrow(), with(&["serve", "--debug"]).command);
        world.failing_health.borrow_mut().clear();

        // Cleared, the container is the one an order without a command always made.
        assert_eq!(change(&plain).unwrap()["outcome"], "applied");
        assert_eq!(*world.command.borrow(), None);
        assert_eq!(change(&plain).unwrap()["outcome"], "unchanged");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_image_whose_docker_health_check_is_not_healthy_switches_back() {
        let (dir, prefix, env) = scratch();
        let place = Place {
            prefix: &prefix,
            environment_dir: &env,
            on_demand: false,
        };
        let world = Rc::new(World::default());
        let engine = Fake(world.clone());
        create(&engine, &place, &input(OLD)).unwrap();
        let mut plain = input(NEW);
        plain.health_check = None;
        // Starting, then unhealthy for good: the check fails after 30 s and the previous container comes back.
        *world.health.borrow_mut() = vec!["starting", "starting", "unhealthy"];
        let wait = Counted::default();
        let error = update(&engine, &place, &plain, &wait, Timing::DEFAULT).unwrap_err();
        assert_eq!(error.code(), "process.upgrade_rolled_back", "{error}");
        assert!(
            error
                .to_string()
                .contains("Docker's health check is unhealthy"),
            "{error}"
        );
        assert_eq!(world.container.borrow().as_ref().unwrap().image, OLD);

        // Starting, then healthy: the update stays.
        *world.health.borrow_mut() = vec!["starting", "starting", "starting", "healthy"];
        let out = update(
            &engine,
            &place,
            &plain,
            &Counted::default(),
            Timing::DEFAULT,
        )
        .unwrap();
        assert_eq!(out["outcome"], "applied");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rollback_checks_the_restored_container_with_the_previous_health_check() {
        let (dir, prefix, env) = scratch();
        let place = Place {
            prefix: &prefix,
            environment_dir: &env,
            on_demand: false,
        };
        let world = Rc::new(World::default());
        let engine = Fake(world.clone());
        let old_hc = HealthCheck {
            command: vec!["old-check".into()],
            timeout_seconds: Some(3),
        };
        let new_hc = HealthCheck {
            command: vec!["new-check".into()],
            timeout_seconds: Some(3),
        };

        // 1. Old container had `old-check`; update changes image and sets `new-check` (which fails).
        // Rollback must check the restored container with `old-check` and report upgrade_rolled_back.
        let mut initial = input(OLD);
        initial.health_check = Some(old_hc.clone());
        create(&engine, &place, &initial).unwrap();

        world.failing_health.borrow_mut().push("new-check".into());
        let mut next = input(NEW);
        next.health_check = Some(new_hc.clone());
        next.previous_health_check = Some(old_hc.clone());
        let err = update(&engine, &place, &next, &Counted::default(), Timing::DEFAULT).unwrap_err();
        assert_eq!(err.code(), "process.upgrade_rolled_back", "{err}");
        assert_eq!(world.container.borrow().as_ref().unwrap().image, OLD);
        let runs = world.health_runs.borrow().clone();
        assert!(
            runs.iter()
                .any(|(img, cmd)| img == NEW && cmd == &["new-check"]),
            "new container must be checked with new health_check: {runs:?}"
        );
        assert!(
            runs.iter()
                .any(|(img, cmd)| img == OLD && cmd == &["old-check"]),
            "restored container must be checked with previous health_check: {runs:?}"
        );
        assert!(
            !runs
                .iter()
                .any(|(img, cmd)| img == OLD && cmd == &["new-check"]),
            "restored container must not be checked with new health_check: {runs:?}"
        );

        // 2. Old container had no health_check; update adds a failing `new-check`.
        // Rollback must run no custom health check on the restored container.
        world.health_runs.borrow_mut().clear();
        let mut add_hc = input(NEW);
        add_hc.health_check = Some(new_hc);
        add_hc.previous_health_check = None;
        let err = update(
            &engine,
            &place,
            &add_hc,
            &Counted::default(),
            Timing::DEFAULT,
        )
        .unwrap_err();
        assert_eq!(err.code(), "process.upgrade_rolled_back", "{err}");
        assert!(
            !world.health_runs.borrow().iter().any(|(img, _)| img == OLD),
            "restored container with no previous health_check must run none: {:?}",
            world.health_runs.borrow()
        );

        // 3. Old container had `old-check`; update clears health_check and the new image crashes.
        // Rollback must still verify the restored container with `old-check`.
        world.health_runs.borrow_mut().clear();
        world.broken.borrow_mut().push(NEW.into());
        let mut drop_hc = input(NEW);
        drop_hc.health_check = None;
        drop_hc.previous_health_check = Some(old_hc);
        let err = update(
            &engine,
            &place,
            &drop_hc,
            &Counted::default(),
            Timing::DEFAULT,
        )
        .unwrap_err();
        assert_eq!(err.code(), "process.upgrade_rolled_back", "{err}");
        assert!(
            world
                .health_runs
                .borrow()
                .iter()
                .any(|(img, cmd)| img == OLD && cmd == &["old-check"]),
            "restored container must run previous health_check even when update cleared it: {:?}",
            world.health_runs.borrow()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn env_files(dir: &Path, id: u64) -> Vec<std::path::PathBuf> {
        let mut files = Vec::new();
        let folder = dir.join(id.to_string());
        if let Ok(entries) = std::fs::read_dir(&folder) {
            files.extend(entries.map(|e| e.unwrap().path()));
        }
        let legacy = dir.join(format!("{id}.env"));
        if legacy.exists() {
            files.push(legacy);
        }
        files.sort();
        files
    }

    #[test]
    fn failed_or_rolled_back_docker_changes_keep_previous_env_and_clean_up_candidate() {
        let (dir, prefix, env) = scratch();
        let place = Place {
            prefix: &prefix,
            environment_dir: &env,
            on_demand: false,
        };
        let world = Rc::new(World::default());
        let engine = Fake(world.clone());

        // 1. Failed first create removes the env file it wrote.
        world.refused.borrow_mut().push(OLD.into());
        assert!(create(&engine, &place, &input(OLD)).is_err());
        assert!(
            env_files(&dir, 7).is_empty(),
            "failed first create must leave no env file: {:?}",
            env_files(&dir, 7)
        );
        world.refused.borrow_mut().clear();

        // 2. Successful create writes a content-addressed env file under <dir>/7/<sha256>.env.
        create(&engine, &place, &input(OLD)).unwrap();
        let initial_files = env_files(&dir, 7);
        assert_eq!(initial_files.len(), 1, "{initial_files:?}");
        assert!(
            initial_files[0].starts_with(dir.join("7")),
            "expected content-addressed path under <dir>/7/: {:?}",
            initial_files[0]
        );
        let initial_text = std::fs::read_to_string(&initial_files[0]).unwrap();
        assert!(initial_text.contains("REDIS_PASSWORD=hunter22\n"));

        // 3. Refused update (READBACK_MISMATCH) with new env cleans candidate and keeps old file.
        let mut rotated = input(NEW);
        rotated
            .environment
            .insert("REDIS_PASSWORD".into(), "new-secret".into());
        world.refused.borrow_mut().push(NEW.into());
        let err = update(
            &engine,
            &place,
            &rotated,
            &Counted::default(),
            Timing::DEFAULT,
        )
        .unwrap_err();
        assert_eq!(err.code(), "process.upgrade_rolled_back", "{err}");
        assert_eq!(env_files(&dir, 7), initial_files);
        assert_eq!(
            std::fs::read_to_string(&initial_files[0]).unwrap(),
            initial_text
        );
        world.refused.borrow_mut().clear();

        // 4. Rolled-back update (verify fails) with new env cleans candidate and keeps old file.
        world.broken.borrow_mut().push(NEW.into());
        let err = update(
            &engine,
            &place,
            &rotated,
            &Counted::default(),
            Timing::DEFAULT,
        )
        .unwrap_err();
        assert_eq!(err.code(), "process.upgrade_rolled_back", "{err}");
        assert_eq!(env_files(&dir, 7), initial_files);
        assert_eq!(
            std::fs::read_to_string(&initial_files[0]).unwrap(),
            initial_text
        );

        // 5. Rolled-back update with cleared env never deletes the running container's old file.
        let mut cleared = input(NEW);
        cleared.environment.clear();
        let err = update(
            &engine,
            &place,
            &cleared,
            &Counted::default(),
            Timing::DEFAULT,
        )
        .unwrap_err();
        assert_eq!(err.code(), "process.upgrade_rolled_back", "{err}");
        assert_eq!(env_files(&dir, 7), initial_files);
        assert_eq!(
            std::fs::read_to_string(&initial_files[0]).unwrap(),
            initial_text
        );

        // 6. Rolled-back update with unchanged env keeps the shared env file.
        let err = update(
            &engine,
            &place,
            &input(NEW),
            &Counted::default(),
            Timing::DEFAULT,
        )
        .unwrap_err();
        assert_eq!(err.code(), "process.upgrade_rolled_back", "{err}");
        assert_eq!(env_files(&dir, 7), initial_files);
        world.broken.borrow_mut().clear();

        // 7. Successful update with new env prunes the old file and keeps only the new one.
        update(
            &engine,
            &place,
            &rotated,
            &Counted::default(),
            Timing::DEFAULT,
        )
        .unwrap();
        let after_files = env_files(&dir, 7);
        assert_eq!(after_files.len(), 1, "{after_files:?}");
        assert_ne!(after_files, initial_files);
        assert!(
            std::fs::read_to_string(&after_files[0])
                .unwrap()
                .contains("REDIS_PASSWORD=new-secret\n")
        );

        // 8. Successful update with cleared env removes the env file and folder.
        update(
            &engine,
            &place,
            &cleared,
            &Counted::default(),
            Timing::DEFAULT,
        )
        .unwrap();
        assert!(env_files(&dir, 7).is_empty());
        assert!(!dir.join("7").exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn startup_healthcheck_command_flows_to_spec_changes_hash_and_reconciles_idempotently() {
        let dir = std::env::temp_dir().join(format!("orbit-docker-{}", uuid::Uuid::new_v4()));
        let (prefix, env) = place(&dir);
        let place = Place {
            prefix: &prefix,
            environment_dir: &env,
            on_demand: false,
        };
        let mut legacy: DockerInput = serde_json::from_value(json!({
            "process_id": 2963,
            "name": "metrics-cadvisor-fixture",
            "runtime": "docker",
            "image": OLD,
            "start": true,
            "startup": {
                "command": ["--listen_ip=10.44.0.3", "--port=19102"],
                "files": {},
                "host_network": true,
                "host_inspection": "cgroups"
            }
        }))
        .unwrap();
        let legacy_order = order(
            &legacy,
            "orbit-process-2963-metrics-cadvisor-fixture",
            false,
            "orbit",
        )
        .unwrap();
        assert_eq!(legacy_order.spec.healthcheck_command, None);

        let healthcheck_cmd = vec![
            "wget".into(),
            "-q".into(),
            "-O".into(),
            "/dev/null".into(),
            "http://10.44.0.3:19102/healthz".into(),
        ];
        let mut fixed = legacy.clone();
        fixed.startup.as_mut().unwrap().healthcheck_command = Some(healthcheck_cmd.clone());
        let fixed_order = order(
            &fixed,
            "orbit-process-2963-metrics-cadvisor-fixture",
            false,
            "orbit",
        )
        .unwrap();
        assert_eq!(fixed_order.spec.healthcheck_command, Some(healthcheck_cmd));
        assert_ne!(
            legacy_order.spec.labels.get(SPEC),
            fixed_order.spec.labels.get(SPEC),
            "adding startup.healthcheck_command must change orbit.process.spec"
        );

        let world = Rc::new(World::default());
        let engine = Fake(world.clone());
        create(&engine, &place, &legacy).unwrap();

        // Negative: unhealthy replacement (e.g. unreachable private healthz) rolls back.
        *world.health.borrow_mut() = vec!["starting", "unhealthy"];
        let err = update(
            &engine,
            &place,
            &fixed,
            &Counted::default(),
            Timing::DEFAULT,
        )
        .unwrap_err();
        assert_eq!(err.code(), "process.upgrade_rolled_back", "{err}");

        // Positive: healthy replacement applies and commits, and a repeat update is unchanged.
        *world.health.borrow_mut() = vec!["starting", "healthy"];
        let applied = update(
            &engine,
            &place,
            &fixed,
            &Counted::default(),
            Timing::DEFAULT,
        )
        .unwrap();
        assert_eq!(applied["outcome"], "applied");
        assert!(world.log.borrow().ends_with(&["commit".to_string()]));

        let repeat = update(
            &engine,
            &place,
            &fixed,
            &Counted::default(),
            Timing::DEFAULT,
        )
        .unwrap();
        assert_eq!(repeat["outcome"], "unchanged");

        // Negative: invalid startup.healthcheck_command is refused by validation.
        legacy.startup.as_mut().unwrap().healthcheck_command = Some(vec![]);
        assert_eq!(legacy.validate().unwrap_err().code(), "process.invalid");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn startup_healthcheck_allows_delayed_t35_and_t65_docker_probes() {
        let (dir, prefix, env) = scratch();
        let place = Place {
            prefix: &prefix,
            environment_dir: &env,
            on_demand: false,
        };
        let legacy: DockerInput = serde_json::from_value(json!({
            "process_id": 2963,
            "name": "metrics-cadvisor-fixture",
            "runtime": "docker",
            "image": OLD,
            "start": true,
            "startup": {
                "command": ["--listen_ip=10.44.0.3", "--port=19102"],
                "files": {},
                "host_network": true,
                "host_inspection": "cgroups"
            }
        }))
        .unwrap();
        let mut fixed = legacy.clone();
        fixed.startup.as_mut().unwrap().healthcheck_command = Some(vec![
            "wget".into(),
            "-q".into(),
            "-O".into(),
            "/dev/null".into(),
            "http://10.44.0.3:19102/healthz".into(),
        ]);

        // Fast healthy (t5), delayed healthy just after t35 and t65 Docker probes, and exact
        // boundary t80 (5 s settle + 75 s window) all commit without restoring, and repeat
        // updates are unchanged.
        for healthy_second in [5, 36, 66, 80] {
            let world = Rc::new(World::default());
            let engine = Fake(world.clone());
            create(&engine, &place, &legacy).unwrap();
            let clock = Rc::new(Counted::default());
            *world.clock.borrow_mut() = Some(clock.clone());
            world
                .healthy_at
                .set(Some(Duration::from_secs(healthy_second)));

            let applied = update(&engine, &place, &fixed, &*clock, Timing::DEFAULT).unwrap();
            assert_eq!(applied["outcome"], "applied", "t={healthy_second}s");
            assert_eq!(clock.elapsed(), Duration::from_secs(healthy_second));
            assert!(world.log.borrow().ends_with(&["commit".to_string()]));
            assert!(
                !world.log.borrow().iter().any(|entry| entry == "restore"),
                "healthy at t={healthy_second}s must not restore: {:?}",
                world.log.borrow()
            );

            let repeat_clock = Rc::new(Counted::default());
            *world.clock.borrow_mut() = Some(repeat_clock.clone());
            let repeat = update(&engine, &place, &fixed, &*repeat_clock, Timing::DEFAULT).unwrap();
            assert_eq!(repeat["outcome"], "unchanged");
            assert_eq!(repeat_clock.elapsed(), Duration::ZERO);
        }

        // Permanently unhealthy candidate still rolls back on the bounded 5 s + 75 s clock and
        // restores the previous container.
        for stuck in [vec!["starting"], vec!["starting", "unhealthy"]] {
            let world = Rc::new(World::default());
            let engine = Fake(world.clone());
            create(&engine, &place, &legacy).unwrap();
            *world.health.borrow_mut() = stuck.clone();
            let clock = Counted::default();
            let err = update(&engine, &place, &fixed, &clock, Timing::DEFAULT).unwrap_err();
            assert_eq!(
                err.code(),
                "process.upgrade_rolled_back",
                "{stuck:?}: {err}"
            );
            assert_eq!(
                clock.elapsed(),
                Duration::from_secs(5 + STARTUP_DOCKER_HEALTH_SECONDS + 5),
                "5 s settle + 75 s candidate health window + 5 s rollback settle ({stuck:?})"
            );
            assert!(world.log.borrow().ends_with(&["restore".to_string()]));
            assert!(!world.log.borrow().iter().any(|entry| entry == "commit"));
            assert_eq!(world.container.borrow().as_ref().unwrap().image, OLD);
        }

        // Crashing/restarting candidate still fails during the 5 s stability check without waiting
        // for the 75 s health window.
        let mut crashing = fixed.clone();
        crashing.image = NEW.into();
        let world = Rc::new(World::default());
        let engine = Fake(world.clone());
        create(&engine, &place, &legacy).unwrap();
        world.broken.borrow_mut().push(NEW.into());
        *world.health.borrow_mut() = vec!["starting"];
        let clock = Counted::default();
        let err = update(&engine, &place, &crashing, &clock, Timing::DEFAULT).unwrap_err();
        assert_eq!(err.code(), "process.upgrade_rolled_back", "{err}");
        assert!(err.to_string().contains("stopped or restarted"), "{err}");
        assert_eq!(clock.elapsed(), Duration::from_secs(5 + 5));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ordinary_explicit_and_rollback_docker_health_deadlines_stay_unchanged() {
        let (dir, prefix, env) = scratch();
        let place = Place {
            prefix: &prefix,
            environment_dir: &env,
            on_demand: false,
        };

        // 1. Ordinary Docker with an image-inherited HEALTHCHECK (no startup.healthcheck_command)
        // keeps the 30 s deadline: t35 passes, t36 rolls back at 5 s + 30 s (+ 5 s rollback).
        let mut ordinary = input(NEW);
        ordinary.health_check = None;
        {
            let world = Rc::new(World::default());
            let engine = Fake(world.clone());
            create(&engine, &place, &input(OLD)).unwrap();
            let clock = Rc::new(Counted::default());
            *world.clock.borrow_mut() = Some(clock.clone());
            world.healthy_at.set(Some(Duration::from_secs(35)));
            let applied = update(&engine, &place, &ordinary, &*clock, Timing::DEFAULT).unwrap();
            assert_eq!(applied["outcome"], "applied");
            assert_eq!(clock.elapsed(), Duration::from_secs(35));
        }
        {
            let world = Rc::new(World::default());
            let engine = Fake(world.clone());
            create(&engine, &place, &input(OLD)).unwrap();
            let clock = Rc::new(Counted::default());
            *world.clock.borrow_mut() = Some(clock.clone());
            world.healthy_at.set(Some(Duration::from_secs(36)));
            let err = update(&engine, &place, &ordinary, &*clock, Timing::DEFAULT).unwrap_err();
            assert_eq!(err.code(), "process.upgrade_rolled_back", "{err}");
            assert_eq!(
                clock.elapsed(),
                Duration::from_secs(5 + check::DEFAULT_HEALTH_SECONDS + 5),
                "ordinary Docker must keep the 30 s health deadline"
            );
            assert_eq!(world.container.borrow().as_ref().unwrap().image, OLD);
        }

        // 2. Explicit Process health_check keeps the standard deadline even when
        // startup.healthcheck_command is present.
        let mut with_explicit = input(NEW);
        with_explicit.startup = Some(orbit_proto::docker::DockerStartup {
            command: None,
            files: BTreeMap::new(),
            host_network: false,
            host_inspection: None,
            healthcheck_command: Some(vec!["/bin/true".into()]),
            check_command: None,
        });
        with_explicit.health_check = Some(HealthCheck {
            command: vec!["redis-cli".into(), "ping".into()],
            timeout_seconds: Some(10),
        });
        {
            let world = Rc::new(World::default());
            let engine = Fake(world.clone());
            create(&engine, &place, &input(OLD)).unwrap();
            let clock = Rc::new(Counted::default());
            *world.clock.borrow_mut() = Some(clock.clone());
            world.healthy_at.set(Some(Duration::from_secs(36)));
            let err =
                update(&engine, &place, &with_explicit, &*clock, Timing::DEFAULT).unwrap_err();
            assert_eq!(err.code(), "process.upgrade_rolled_back", "{err}");
            assert_eq!(
                clock.elapsed(),
                Duration::from_secs(5 + check::DEFAULT_HEALTH_SECONDS + 5),
                "explicit Process health_check must keep max(own, 30 s) deadline"
            );
        }

        // 3. Rollback / after_revert verification resets to the standard 30 s Docker deadline
        // rather than reusing the failed candidate's 75 s startup override window.
        let mut candidate = input(NEW);
        candidate.health_check = None;
        candidate.startup = Some(orbit_proto::docker::DockerStartup {
            command: None,
            files: BTreeMap::new(),
            host_network: false,
            host_inspection: None,
            healthcheck_command: Some(vec!["/bin/true".into()]),
            check_command: None,
        });
        {
            let world = Rc::new(World::default());
            let engine = Fake(world.clone());
            create(&engine, &place, &input(OLD)).unwrap();
            *world.health.borrow_mut() = vec!["starting", "unhealthy"];
            *world.restored_health.borrow_mut() = vec!["unhealthy"];
            let clock = Counted::default();
            let err = update(&engine, &place, &candidate, &clock, Timing::DEFAULT).unwrap_err();
            assert_eq!(err.code(), "process.rollback_failed", "{err}");
            assert_eq!(
                clock.elapsed(),
                Duration::from_secs(
                    (5 + STARTUP_DOCKER_HEALTH_SECONDS) + (5 + check::DEFAULT_HEALTH_SECONDS)
                ),
                "rollback verification must use the 30 s Docker deadline, not 75 s"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
