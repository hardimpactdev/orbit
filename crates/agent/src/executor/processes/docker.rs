//! A docker Process: one container on the node, named `<prefix>-process-<id>-<name>` and labelled with its owner. The
//! image is the Process's version: `process.update` with a new image pulls it, replaces the container, checks it with
//! the shared step ([`super::check`]) and, when the check fails, switches back to the previous container with its own
//! image, settings and writable layer.
//!
//! Ported from the old Orbit agent: the ownership labels and their check from `apps/agent/src/commands/processes.rs`
//! (`owned_container`), and the pull and replace from `apps/agent/crates/docker` (`docker.image.ensure`,
//! `docker.container.ensure` with `create`), now [`orbit_docker`]. The replace keeps the previous container parked
//! until the check passes ([`orbit_docker::container_update`]).

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};

use super::check::{self, Checked, Failure, HealthCheck, Revert, Run, Timing, Wait};
use super::unit::{Output, ProcessError, System, converge_failed, invalid, unit_name};

/// The labels that mark a container as a Process's own, as the old Orbit agent set them.
pub const MANAGED: &str = "orbit.managed";
pub const KIND: &str = "orbit.container.kind";
pub const PROCESS_ID: &str = "orbit.process.id";

/// The code of a replacement that did not read back as ordered; the replace has restored the previous container.
const READBACK_MISMATCH: &str = "docker.readback_mismatch";

/// How long a pull may take.
const PULL_SECONDS: u64 = 600;
/// How long one container change may take.
const CHANGE_SECONDS: u64 = 180;

/// A docker Process as `process.create` and `process.update` name it.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DockerInput {
    pub process_id: u64,
    pub name: String,
    /// Always `docker`.
    pub runtime: String,
    /// `repository@sha256:<64 hex>`: the version.
    pub image: String,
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
    pub start: bool,
}

/// Whether `params` name a docker Process.
pub fn is_docker(params: &Value) -> bool {
    params.get("runtime").and_then(Value::as_str) == Some("docker")
}

impl DockerInput {
    fn container(&self, prefix: &str) -> Result<String, ProcessError> {
        let unit = unit_name(prefix, self.process_id, &self.name)?;
        Ok(unit.trim_end_matches(".service").to_owned())
    }

    fn validate(&self) -> Result<(String, String), ProcessError> {
        if self.runtime != "docker" {
            return Err(invalid("runtime"));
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
            check.validate().map_err(|e| invalid(&e))?;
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
}

/// A previous container parked beside its replacement.
pub trait Parked {
    fn commit(self: Box<Self>) -> Result<(), String>;
    fn restore(self: Box<Self>) -> Result<(), String>;
}

/// The Docker Engine. Tests answer for it.
pub trait Engine {
    fn read(&self, name: &str) -> Result<Option<Found>, String>;
    fn pull(&self, repository: &str, digest: &str) -> Result<(), String>;
    /// Creates or converges the container; answers the changes and the parked previous container after a replace.
    fn apply(&self, order: &Value) -> Result<(u32, Option<Box<dyn Parked>>), String>;
    /// Runs the health check in the container.
    fn health(&self, name: &str, command: &[String]) -> Result<(), String>;
}

/// The node's Docker Engine through [`orbit_docker`], and the `docker` command for `exec`.
pub struct Docker;

impl Parked for orbit_docker::Held {
    fn commit(self: Box<Self>) -> Result<(), String> {
        (*self).commit().map_err(|f| failure("commit", &f))
    }
    fn restore(self: Box<Self>) -> Result<(), String> {
        (*self).restore().map_err(|f| failure("restore", &f))
    }
}

/// A failure's code for the Gateway; its detail, which may quote Docker, only in the agent's log.
fn failure(step: &str, f: &orbit_docker::Failure) -> String {
    tracing::warn!(step, code = f.code, detail = %f.detail, "docker step failed");
    f.code.to_owned()
}

impl Engine for Docker {
    fn read(&self, name: &str) -> Result<Option<Found>, String> {
        match orbit_docker::container_read(
            &json!({"name": name, "labels": [MANAGED, KIND, PROCESS_ID], "timeout_seconds": 30}),
        ) {
            Ok(c) => {
                let labels = c.labels.unwrap_or_default();
                let marked = labels.get(MANAGED).map(String::as_str) == Some("true")
                    && labels.get(KIND).map(String::as_str) == Some("process");
                Ok(Some(Found {
                    image: c.image,
                    status: c.status,
                    started_at: c.started_at,
                    owner: marked.then(|| labels.get(PROCESS_ID).cloned()).flatten(),
                }))
            }
            // The read gives one code for every failure; the change that follows reads again and fails on its own.
            Err(f) if f.code == "docker.container_missing" => Ok(None),
            Err(f) => Err(failure("read", &f)),
        }
    }

    fn pull(&self, repository: &str, digest: &str) -> Result<(), String> {
        orbit_docker::image_ensure(
            &json!({"name": repository, "digest": digest, "state": "present",
            "timeout_seconds": PULL_SECONDS}),
        )
        .map(drop)
        .map_err(|f| failure("pull", &f))
    }

    fn apply(&self, order: &Value) -> Result<(u32, Option<Box<dyn Parked>>), String> {
        let update = orbit_docker::container_update(order).map_err(|f| failure("apply", &f))?;
        Ok((
            update.changes,
            update.held.map(|h| Box::new(h) as Box<dyn Parked>),
        ))
    }

    fn health(&self, name: &str, command: &[String]) -> Result<(), String> {
        let mut argv = vec!["docker".to_owned(), "exec".into(), name.into()];
        argv.extend(command.iter().cloned());
        check::run_health(&mut System, &argv)
    }
}

/// Where a docker Process's files live on the node.
pub struct Place<'a> {
    pub prefix: &'a str,
    /// `/etc/<prefix>/processes`: the root-only environment files.
    pub environment_dir: &'a str,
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

/// The order for [`orbit_docker::container_update`]: the container as the Process names it.
fn order(input: &DockerInput, name: &str, env: Option<&str>) -> Value {
    let mut order = json!({
        "name": name,
        "state": if input.start { "running" } else { "stopped" },
        "image": input.image,
        "mounts": input.mounts,
        "ports": input.ports,
        "restart": input.restart_policy.as_deref().unwrap_or("unless-stopped"),
        "labels": {MANAGED: "true", KIND: "process", PROCESS_ID: input.process_id.to_string()},
        "timeout_seconds": CHANGE_SECONDS,
        "create": true,
    });
    if let Some(env) = env {
        order["env"] = json!(env);
    }
    order
}

/// Writes the root-only environment file, or removes it when the Process has none.
fn write_environment(
    input: &DockerInput,
    place: &Place<'_>,
) -> Result<Option<String>, ProcessError> {
    let path = format!("{}/{}.env", place.environment_dir, input.process_id);
    let io_fail = |step: &str, e: std::io::Error| converge_failed(step.into(), Output::io(&e));
    if input.environment.is_empty() {
        match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(io_fail("remove-environment", e));
            }
            _ => return Ok(None),
        }
    }
    let content: String = input
        .environment
        .iter()
        .map(|(k, v)| format!("{k}={v}\n"))
        .collect();
    std::fs::DirBuilder::new()
        .recursive(true)
        .create(place.environment_dir)
        .map_err(|e| io_fail("prepare-environment", e))?;
    super::unit::write_root_file(Path::new(&path), &content, 0o600)
        .map_err(|e| io_fail("write-environment", e))?;
    Ok(Some(path))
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
    owned(engine, &name, input.process_id)?;
    engine
        .pull(&repository, &digest)
        .map_err(|c| docker_failed("pull", c))?;
    let env = write_environment(input, place)?;
    let (changes, parked) = engine
        .apply(&order(input, &name, env.as_deref()))
        .map_err(|c| docker_failed("create", c))?;
    if let Some(parked) = parked {
        parked.commit().map_err(|c| docker_failed("commit", c))?;
    }
    Ok(
        json!({"container": name, "image": input.image, "changed": changes > 0, "state": state(engine, &name)}),
    )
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
    let Some(before) = owned(engine, &name, input.process_id)? else {
        return Err(ProcessError::NotFound {
            step: "read".into(),
        });
    };
    engine
        .pull(&repository, &digest)
        .map_err(|c| docker_failed("pull", c))?;
    let env = write_environment(input, place)?;
    let (changes, parked) = match engine.apply(&order(input, &name, env.as_deref())) {
        Ok(applied) => applied,
        // The replacement did not read back as ordered, such as a container that exits at once: the replace has put
        // the previous container back already. Read that it runs as before.
        Err(code) if code == READBACK_MISMATCH => {
            return Err(match engine.read(&name) {
                Ok(Some(now)) if now.image == before.image && now.status == before.status => {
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
        Err(code) => return Err(docker_failed("replace", code)),
    };
    let answer = |outcome: &str| {
        json!({"container": name, "image": input.image, "previous_image": before.image,
            "outcome": outcome, "state": state(engine, &name)})
    };
    let Some(parked) = parked else {
        return Ok(answer(if changes > 0 { "applied" } else { "unchanged" }));
    };
    if !input.start {
        parked.commit().map_err(|c| docker_failed("commit", c))?;
        return Ok(answer("applied"));
    }
    let parked = std::cell::Cell::new(Some(parked));
    let mut targets: Vec<Box<dyn Checked + '_>> = vec![Box::new(Container {
        engine,
        name: name.clone(),
        health_check: input.health_check.clone(),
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
            Ok(answer("applied"))
        }
        Err(Failure::RolledBack { reason }) => Err(ProcessError::UpgradeRolledBack {
            detail: format!("{reason}; {name} runs {} again", before.image),
        }),
        Err(
            Failure::RollbackFailed { reason, why } | Failure::RollbackUnavailable { reason, why },
        ) => Err(ProcessError::RollbackFailed {
            step: "switch-back".into(),
            output: Output {
                exit_code: 1,
                stdout: String::new(),
                stderr: format!("{reason}; {why}"),
            },
        }),
    }
}

/// A docker Process in the shared check: its replace started it, so a restart does nothing.
struct Container<'a> {
    engine: &'a dyn Engine,
    name: String,
    health_check: Option<HealthCheck>,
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
            Some(f) => Ok(Run {
                up: f.status == "running",
                start: f.started_at,
            }),
            None => Err("the container is gone".into()),
        }
    }
    fn health(&mut self) -> Option<Result<(), String>> {
        let command = &self.health_check.as_ref()?.command;
        Some(self.engine.health(&self.name, command))
    }
    fn health_within(&self) -> Duration {
        self.health_check.as_ref().map_or(Duration::ZERO, |c| {
            Duration::from_secs(c.timeout_seconds.unwrap_or(check::DEFAULT_HEALTH_SECONDS))
        })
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
        reads: Cell<u32>,
        log: RefCell<Vec<String>>,
    }

    struct Fake(Rc<World>);

    struct Park(Rc<World>);
    impl Parked for Park {
        fn commit(self: Box<Self>) -> Result<(), String> {
            self.0.log.borrow_mut().push("commit".into());
            *self.0.parked.borrow_mut() = None;
            Ok(())
        }
        fn restore(self: Box<Self>) -> Result<(), String> {
            self.0.log.borrow_mut().push("restore".into());
            let back = self.0.parked.borrow_mut().take();
            *self.0.container.borrow_mut() = back;
            Ok(())
        }
    }

    impl Engine for Fake {
        fn read(&self, _: &str) -> Result<Option<Found>, String> {
            let w = &self.0;
            w.reads.set(w.reads.get() + 1);
            let mut found = w.container.borrow().clone();
            if let Some(f) = &mut found
                && w.broken.borrow().contains(&f.image)
            {
                f.started_at = w.reads.get().to_string();
            }
            Ok(found)
        }
        fn pull(&self, repository: &str, digest: &str) -> Result<(), String> {
            self.0
                .log
                .borrow_mut()
                .push(format!("pull {repository}@{digest}"));
            Ok(())
        }
        fn apply(&self, order: &Value) -> Result<(u32, Option<Box<dyn Parked>>), String> {
            let image = order["image"].as_str().unwrap().to_owned();
            let w = &self.0;
            if w.refused.borrow().contains(&image) {
                return Err(READBACK_MISMATCH.into());
            }
            let now = Found {
                image: image.clone(),
                status: "running".into(),
                started_at: "t".into(),
                owner: order["labels"][PROCESS_ID].as_str().map(str::to_owned),
            };
            let before = w.container.borrow_mut().replace(now);
            match before {
                Some(b) if b.image == image => Ok((0, None)),
                Some(b) => {
                    *w.parked.borrow_mut() = Some(b);
                    Ok((1, Some(Box::new(Park(w.clone())))))
                }
                None => Ok((1, None)),
            }
        }
        fn health(&self, _: &str, _: &[String]) -> Result<(), String> {
            Ok(())
        }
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
        };
        let world = Rc::new(World::default());
        let engine = Fake(world.clone());
        let out = create(&engine, &place, &input(OLD)).unwrap();
        assert_eq!(out["container"], "orbit-process-7-redis");
        let file = dir.join("7.env");
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "REDIS_PASSWORD=hunter22\n"
        );
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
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
    fn an_image_that_keeps_restarting_switches_back_to_the_previous_container() {
        let dir = std::env::temp_dir().join(format!("orbit-docker-{}", uuid::Uuid::new_v4()));
        let (prefix, env) = place(&dir);
        let place = Place {
            prefix: &prefix,
            environment_dir: &env,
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

    #[test]
    fn a_replacement_that_exits_before_its_read_back_is_a_rollback() {
        let dir = std::env::temp_dir().join(format!("orbit-docker-{}", uuid::Uuid::new_v4()));
        let (prefix, env) = place(&dir);
        let place = Place {
            prefix: &prefix,
            environment_dir: &env,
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

    #[test]
    fn a_container_of_another_owner_or_no_container_is_refused() {
        let dir = std::env::temp_dir().join(format!("orbit-docker-{}", uuid::Uuid::new_v4()));
        let (prefix, env) = place(&dir);
        let place = Place {
            prefix: &prefix,
            environment_dir: &env,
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
}
