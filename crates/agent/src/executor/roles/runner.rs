//! Carries out [`Step`]s on the node, as root, and reports each step and whether it changed
//! anything. The first failure in plan order names its step.
//!
//! Files, folders, links and removals go through `orbit-host`'s `file_ensure`, and units through
//! its `manager_ensure` and `unit_ensure`; packages, users and the HTTP wait stay commands
//! here, with fixed arguments.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::Path;
use std::process::Output;
use std::time::{Duration, Instant};

use orbit_agent_database::server as database_server;
use orbit_host::{FileEnsure, ManagerEnsure, NodeSystem, Owner, System, UnitEnsure, UnitState};
use orbit_proto::ActionError;
use serde_json::{Value, json};

use super::{Owned, Step, prerequisites};

mod development;

/// Runs `steps` in a run of their own. Returns one `{"step", "changed"}` entry per step.
pub fn run(steps: &[Step]) -> Result<Vec<Value>, String> {
    Run::default()
        .steps(steps)
        .map_err(|error| error.to_string())
}

/// A short, secret-free description of a step.
pub(super) fn describe(step: &Step) -> String {
    match step {
        Step::OsRelease { .. } => "os release check".into(),
        Step::Packages(p) => format!("packages {}", p.join(" ")),
        Step::User { name, .. } => format!("user {name}"),
        Step::Dir(o) => format!("dir {}", o.path),
        Step::File { owned, .. } => format!("file {}", owned.path),
        Step::KeyFile { owned, .. } => format!("key file {}", owned.path),
        Step::DropIn { owned, .. } => format!("drop-in {}", owned.path),
        Step::Sysctl { owned, key, value } => format!("sysctl {key} = {value} in {}", owned.path),
        Step::DatabaseServersRunning { prefix, .. } => {
            format!("database server containers under {prefix} running")
        }
        Step::Link { path, target } => format!("link {path} -> {target}"),
        Step::Fetch { dest, .. } => format!("fetch {dest}"),
        Step::FetchConnServer { id, .. } => format!("fetch Conn Server {id}"),
        Step::RuntimeConnServer { id, .. } => format!("runtime conn-server {id}"),
        Step::RuntimeRelease {
            language, version, ..
        } => format!("runtime {} {version}", language.folder()),
        Step::RuntimeTool(tool) => tool.describe(),
        Step::RuntimeAgentCli { cli, version, .. } => {
            format!("runtime {} {version}", cli.folder())
        }
        Step::RuntimePrune { root, .. } => format!("prune runtime {root}"),
        Step::CaddyBinary { binary, .. } => format!("caddy binary {binary}"),
        Step::CaddyPrune { versions_dir, .. } => format!("prune caddy {versions_dir}"),
        Step::IncusInstall { .. } => "incus install".into(),
        Step::InstanceHostFree(r) => format!("instance host {} free", r.project),
        Step::InstanceHostRemove(r) => format!("remove instance host {}", r.project),
        Step::Service { unit, .. } => format!("service {unit}"),
        Step::DisableStockUnit { unit } => format!("disable stock unit {unit}"),
        Step::InstanceHost(h) => format!("instance host {}", h.project),
        Step::InstanceImage(i) => format!("instance image {}/{}", i.project, i.image),
        Step::DatabaseRemove { prefix, .. } => format!("remove database servers under {prefix}"),
        Step::WaitHttp { url, .. } => format!("wait for {url}"),
        Step::Release {
            package, version, ..
        } => format!("release tool {package} {version}"),
        Step::ReverbContainer(r) => format!("reverb container {}", r.name),
        Step::RemoveReverb(name) => format!("remove Reverb container {name}"),
        Step::MailpitBind(b) => format!("mailpit settings {}", b.file.path),
        Step::MailpitAnswers(b) => format!("wait for Mailpit SMTP on {}", b.interface),
        Step::Caddy(c) => c.describe(),
        Step::RemoveUnit { unit } => format!("remove unit {unit}"),
        Step::Remove { path } => format!("remove {path}"),
        Step::ClearFolder { path } => format!("clear {path}"),
        Step::RemoveUser { name } => format!("remove user {name}"),
        Step::NatsBroker(b) => b.describe(),
    }
}

/// One run of steps, which can span several roles: `node.converge` runs all its roles in one
/// run, so a path one role changes (a runtime's `current` link) restarts the services of a later
/// role that depend on it.
#[derive(Default)]
pub struct Run {
    provider_links: BTreeMap<String, super::runtime::AgentCli>,
    verified_providers: HashSet<String>,
    /// The links of agent CLIs whose approved release could not be installed in this run: they keep their target.
    failed_provider_links: HashSet<String>,
    pub provider_changed: bool,
    /// Why the first approved agent CLI release that failed did not install, for the agent's own log and tests. The
    /// role's other steps still run; the CLI's step drifts, so the next converge tries again, and the node reports the
    /// failure ([`orbit_agent::provider_cli::report`]).
    pub provider_failure: Option<String>,
    /// Paths that changed in this run; services restart or reload on them.
    changed: HashSet<String>,
    /// A unit file changed and systemd has not reloaded since.
    units_dirty: bool,
    apt_updated: bool,
    /// dpkg's installed packages, read once per run and again after an install.
    packages: Option<BTreeSet<String>>,
    /// The address the Hub records for each development container on the node, by container name, when
    /// `node.converge` carries them: the instance-host step pins a running container's unpinned NIC to it.
    dev_addresses: Option<BTreeMap<String, String>>,
    /// Problems steps met that do not fail them, such as a development container app-dev could not pin, each naming
    /// what it concerns. [`Run::take_problems`] hands them to the role's outcome.
    problems: Vec<String>,
}

/// An `orbit-host` failure as a step error.
fn host_error(failure: orbit_host::Failure) -> String {
    format!("{}: {}", failure.code, failure.detail)
}

fn ensure(request: FileEnsure<'_>) -> Result<bool, String> {
    orbit_host::file_ensure(&NodeSystem::new(), request)
        .map(orbit_host::Changes::changed)
        .map_err(host_error)
}

fn owner(o: &Owned) -> Owner {
    Owner {
        user: o.owner.clone(),
        group: o.group.clone(),
        mode: format!("{:04o}", o.mode),
    }
}

fn measured(
    step: &Step,
    apply: impl FnOnce() -> Result<bool, ActionError>,
) -> Result<Value, ActionError> {
    let what = describe(step);
    let started = Instant::now();
    let changed = apply().map_err(|err| err.in_phase(&what))?;
    let elapsed_ms = started.elapsed().as_millis() as u64;
    tracing::info!(step = %what, changed, elapsed_ms, "role step");
    Ok(json!({"step": what, "changed": changed}))
}

impl Run {
    /// Carries the Hub's recorded development container addresses, by container name, to the instance-host step.
    pub fn with_dev_addresses(mut self, addresses: BTreeMap<String, String>) -> Self {
        self.dev_addresses = Some(addresses);
        self
    }

    /// Records a problem a role met that does not fail it, for the role's outcome.
    pub fn problem(&mut self, problem: String) {
        self.problems.push(problem);
    }

    /// The problems steps met since the last call, which did not fail them.
    pub fn take_problems(&mut self) -> Vec<String> {
        std::mem::take(&mut self.problems)
    }

    /// Runs the steps and reports them in plan order.
    pub fn steps(&mut self, steps: &[Step]) -> Result<Vec<Value>, ActionError> {
        prerequisites::check_paths(steps)?;
        development::execute(self, steps)
    }

    /// Standalone Conn hosts only own the provider cache entries and links.
    /// The portable publisher refuses unmanaged destinations. No role, apt
    /// package, service or other part of the development runtime is applied.
    pub(crate) fn providers(
        &mut self,
        root: &str,
        cache: &str,
        pins: &[orbit_agent::provider_cli::Pin],
    ) -> Result<(), ActionError> {
        use std::os::unix::fs::MetadataExt as _;
        for path in [
            Path::new(root).to_owned(),
            Path::new(root).join("bin"),
            Path::new(cache).to_owned(),
        ] {
            if let Ok(meta) = fs::symlink_metadata(path)
                && (!meta.is_dir()
                    || meta.uid() != rustix::process::geteuid().as_raw()
                    || meta.mode() & 0o022 != 0)
            {
                return Err("unmanaged provider directory".to_owned().into());
            }
        }
        for step in super::runtime::provider_steps(root, cache, pins) {
            self.step(&step)?;
        }
        if self.provider_failure.is_some() {
            return Err(ActionError::coded(
                orbit_proto::provider_cli::INSTALL_FAILED,
                "an approved provider CLI did not install",
            ));
        }
        Ok(())
    }

    fn step(&mut self, step: &Step) -> Result<bool, ActionError> {
        let result = match step {
            Step::OsRelease { releases } => {
                check_os_release(Path::new("/etc/os-release"), releases)
                    .map_err(|error| ActionError::from(error).with_code("role.os_unsupported"))?;
                Ok(false)
            }
            Step::Packages(names) => return self.packages(names),
            Step::User { name, home } => user(name, home),
            Step::Dir(o) => ensure(FileEnsure::Directory {
                path: o.path.clone(),
                owner: owner(o),
            }),
            Step::File {
                owned,
                content,
                check,
            } => {
                let changed = write_file(owned, content.as_bytes(), check.as_deref())?;
                self.mark(&owned.path, changed);
                Ok(changed)
            }
            Step::KeyFile { owned, content } => {
                let changed = write_file(owned, content.0.as_bytes(), None)?;
                self.mark(&owned.path, changed);
                Ok(changed)
            }
            Step::DropIn { owned, content } => {
                // The unit's drop-in folder, which other drop-ins may share.
                if let Some(folder) = Path::new(&owned.path).parent().and_then(Path::to_str) {
                    let folder = Owned::root(folder, 0o755);
                    ensure(FileEnsure::Directory {
                        owner: owner(&folder),
                        path: folder.path,
                    })?;
                }
                let changed = write_file(owned, content.as_bytes(), None)?;
                // Not marked: a drop-in orders the unit's next start and never restarts a running unit.
                if drop_in_reloads(changed, &owned.path, super::check::read_unit) {
                    manager()?;
                }
                Ok(changed)
            }
            Step::Sysctl { owned, key, value } => {
                let written = write_file(owned, sysctl_line(key, value).as_bytes(), None)?;
                let live = sysctl_live(key).as_deref() == Some(value.as_str());
                if !live {
                    command(&["sysctl", "--quiet", "-w", &format!("{key}={value}")])?;
                }
                Ok(written || !live)
            }
            Step::DatabaseServersRunning { prefix, active } => {
                match database_server::read_active(active)? {
                    Some(active) => {
                        database_server::start_stopped(&database_server::Docker, prefix, &active)
                    }
                    // No converge or server create named the active servers yet: none is known to be live.
                    None => Ok(false),
                }
            }
            Step::Link { path, target } => {
                if self.failed_provider_links.contains(path) {
                    return Ok(false);
                }
                let changed = if let Some(cli) = self.provider_links.get(path) {
                    let changed = orbit_agent::provider_cli::switch(Path::new(path), target, *cli)?;
                    self.provider_changed |= changed;
                    changed
                } else {
                    link(path, target)?
                };
                self.mark(path, changed);
                Ok(changed)
            }
            Step::Fetch { url, sha256, dest } => {
                let changed = fetch(url, sha256, Path::new(dest))?;
                self.mark(dest, changed);
                Ok(changed)
            }
            Step::FetchConnServer {
                root,
                id,
                sha256,
                bytes,
                url,
                dest,
            } => {
                let changed = fetch_conn_server(
                    Path::new(root),
                    id,
                    sha256,
                    *bytes,
                    url.as_deref(),
                    Path::new(dest),
                )?;
                self.mark(dest, changed);
                Ok(changed)
            }
            Step::RuntimeConnServer { root, id, archive } => {
                let changed =
                    super::runtime::install_conn_server(Path::new(root), id, Path::new(archive))?;
                self.mark(root, changed);
                self.mark(archive, changed);
                Ok(changed)
            }
            Step::RuntimeRelease {
                language,
                root,
                minor,
                version,
                arch,
                archive,
            } => {
                let changed = super::runtime::install_release(
                    *language,
                    Path::new(root),
                    minor,
                    version,
                    *arch,
                    archive.as_ref(),
                    &orbit_host::NodeSystem::new(),
                )?;
                // A change marks the paths it names.
                self.mark(root, changed);
                if let Some(archive) = archive {
                    self.mark(&archive.dest, changed);
                }
                Ok(changed)
            }
            Step::RuntimeTool(tool) => {
                let changed = super::runtime::install_tool(tool)?;
                // A change marks the paths it names.
                let (root, archive) = tool.input();
                self.mark(root, changed);
                self.mark(&archive.dest, changed);
                Ok(changed)
            }
            Step::RuntimeAgentCli {
                cli,
                root,
                version,
                archive,
            } => {
                if self.verified_providers.contains(&archive.dest) {
                    return Ok(false);
                }
                let installed = orbit_agent::provider_cli::installed(
                    Path::new(root),
                    *cli,
                    version,
                    &archive.sha256,
                );
                let name = cli.folder();
                let outcome = if installed {
                    Ok(false)
                } else {
                    archive.obtain().and_then(|download| {
                        super::runtime::install_agent_cli(
                            *cli,
                            Path::new(root),
                            version,
                            &archive.sha256,
                            download,
                        )
                    })
                };
                let changed = match outcome {
                    Ok(changed) => changed,
                    Err(error) => {
                        // Never point a link at a release that is not there; the previous one keeps serving.
                        tracing::warn!(cli = name, version, %error, "approved provider CLI did not install");
                        self.provider_failure.get_or_insert(error);
                        self.failed_provider_links
                            .insert(format!("{root}/{name}/current"));
                        self.failed_provider_links
                            .insert(format!("{root}/bin/{name}"));
                        self.problem(format!(
                            "{name} {version}: {}",
                            orbit_proto::provider_cli::INSTALL_FAILED
                        ));
                        return Ok(false);
                    }
                };
                self.verified_providers.insert(archive.dest.clone());
                self.provider_links
                    .insert(format!("{root}/{name}/current"), *cli);
                self.provider_links
                    .insert(format!("{root}/bin/{name}"), *cli);
                self.provider_changed |= changed;
                // A change marks the paths it names.
                self.mark(root, changed);
                self.mark(&archive.dest, changed);
                Ok(changed)
            }
            Step::CaddyBinary {
                package,
                binary,
                version,
            } => {
                let path = Path::new(binary);
                let changed = !super::caddy::binary::installed(path)
                    && super::caddy::binary::install(package.obtain()?, path, version)?;
                // A change marks the paths it names, so the binary restarts Caddy.
                self.mark(binary, changed);
                self.mark(&package.dest, changed);
                Ok(changed)
            }
            Step::RuntimePrune { root, keep } => super::runtime::prune(Path::new(root), keep),
            Step::CaddyPrune {
                versions_dir,
                keep_version,
                cache_dir,
            } => super::caddy::prune(Path::new(versions_dir), keep_version, Path::new(cache_dir)),
            Step::IncusInstall {
                packages,
                nested_conf,
            } => {
                let changed = super::instances::incus_install(packages, nested_conf)?;
                self.mark(nested_conf, changed);
                Ok(changed)
            }
            Step::InstanceHostFree(r) => {
                if Path::new(orbit_incus::DEFAULT_SOCKET).exists() {
                    super::instances::host_free(&orbit_incus::Local::default(), r)?;
                }
                Ok(false)
            }
            Step::InstanceHostRemove(r) => {
                if !Path::new(orbit_incus::DEFAULT_SOCKET).exists() {
                    return Ok(false);
                }
                super::instances::host_remove(&orbit_incus::Local::default(), r)
            }
            Step::Service {
                unit,
                restart_when,
                reload_when,
            } => self.service(unit, restart_when, reload_when),
            Step::DisableStockUnit { unit } => Ok(disable_stock_unit(&NodeSystem::new(), unit)),
            Step::InstanceHost(host) => {
                let (changed, problems) =
                    super::instances::converge(host, self.dev_addresses.as_ref())?;
                self.problems.extend(problems);
                Ok(changed)
            }
            Step::InstanceImage(img) => super::instances::build_image(img),
            Step::DatabaseRemove { prefix, purge } => database_server::remove_all(prefix, *purge),
            Step::WaitHttp { url, secs } => wait_http(url, *secs).map(|()| false),
            Step::Release {
                prefix,
                package,
                version,
                artifact,
                source,
            } => {
                let (link, changed) = release(prefix, package, version, artifact, source)?;
                self.mark(&link, changed);
                return Ok(changed);
            }
            Step::ReverbContainer(container) => super::websocket::converge(container),
            Step::RemoveReverb(name) => super::websocket::remove(name),
            Step::MailpitBind(bind) => {
                let changed = write_file(
                    &bind.file,
                    super::mailpit::environment(bind, bind.target()?).as_bytes(),
                    None,
                )?;
                self.mark(&bind.file.path, changed);
                Ok(changed)
            }
            Step::MailpitAnswers(bind) => {
                let target = bind.target()?;
                if super::mailpit::answers(target, Duration::from_secs(30)) {
                    Ok(false)
                } else {
                    Err(format!(
                        "mail.smtp_unreachable: no SMTP greeting from {target}"
                    ))
                }
            }
            Step::Caddy(change) => change.apply(&self.changed),
            Step::RemoveUnit { unit } => self.remove_unit(&NodeSystem::new(), unit),
            Step::Remove { path } => {
                let changed = ensure(FileEnsure::Absent {
                    path: path.clone(),
                    recursive: true,
                })?;
                // A removed drop-in, like a written one, reloads systemd at once and restarts nothing.
                if changed && is_drop_in(path) {
                    manager()?;
                } else {
                    self.mark(path, changed);
                }
                Ok(changed)
            }
            Step::ClearFolder { path } => {
                clear_folder(Path::new(path)).map_err(|error| format!("clear {path}: {error}"))
            }
            // Reloads systemd itself when its unit file changes, and never restarts a running broker.
            Step::NatsBroker(broker) => return super::nats::apply(broker, &super::nats::System),
            Step::RemoveUser { name } => match crate::executor::accounts::user(name) {
                Ok(Some(user)) => remove_user(&NodeSystem::new(), name, user.uid).map(|()| true),
                Ok(None) => Ok(false),
                Err(error) => Err(format!("read user {name}: {error}")),
            },
        };
        result.map_err(ActionError::from)
    }

    fn mark(&mut self, path: &str, changed: bool) {
        if changed {
            self.changed.insert(path.to_string());
            if path.starts_with("/etc/systemd/system/") {
                self.units_dirty = true;
            }
        }
    }

    fn packages(&mut self, names: &[String]) -> Result<bool, ActionError> {
        // One read of dpkg's status per run (a held package counts as installed), not one
        // dpkg-query per package; read again after an install.
        let installed = self
            .packages
            .get_or_insert_with(|| crate::observer::packages::installed().into_keys().collect());
        let missing: Vec<&str> = names
            .iter()
            .filter(|entry| !entry.split('|').any(|p| installed.contains(p)))
            .map(|entry| entry.split('|').next().unwrap_or(entry))
            .collect();
        if missing.is_empty() {
            return Ok(false);
        }
        self.packages = None;
        let apt = |args: &[&str]| {
            let mut argv = vec!["apt-get", "-o", "DPkg::Lock::Timeout=300"];
            argv.extend_from_slice(args);
            command_output(
                &argv,
                &[
                    ("LC_ALL", "C"),
                    ("DEBIAN_FRONTEND", "noninteractive"),
                    ("NEEDRESTART_MODE", "l"),
                ],
            )
        };
        if !self.apt_updated {
            command_result("apt-get update", apt(&["update", "-q"])?)?;
            self.apt_updated = true;
        }
        install_prerequisites(&missing, apt)?;
        Ok(true)
    }

    fn service(
        &mut self,
        unit: &str,
        restart_when: &[String],
        reload_when: &[String],
    ) -> Result<bool, String> {
        // Read before the reload below: a reload clears `NeedDaemonReload`, and a unit whose
        // file changed outside this run must still restart.
        let before = super::check::read_unit(unit);
        if self.units_dirty || before.as_ref().is_some_and(|u| u.need_reload) {
            manager()?;
            self.units_dirty = false;
        }
        let started = orbit_host::unit_ensure(
            &orbit_host::NodeSystem::new(),
            &UnitEnsure {
                unit: unit.into(),
                enabled: true,
                state: UnitState::Running,
                budget_ms: 60_000,
            },
        )
        .map_err(host_error)?
        .changed();
        if started {
            // A unit that just started runs the files on disk now.
            return Ok(true);
        }
        let paths = super::check::restart_paths(unit, restart_when);
        let action = self.action(&paths, reload_when, || {
            before
                .as_ref()
                .is_some_and(|u| super::check::stale(u, &paths, &super::check::Clock::now()))
        });
        match action {
            Some(verb) => {
                command(&["systemctl", verb, unit])?;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// What a running unit needs: `restart` when its unit file, binary or another path in
    /// `restart` changed in this run, or `stale` says it started before the node changed;
    /// `reload` when only configuration it reloads changed in this run.
    fn action(
        &self,
        restart: &[String],
        reload: &[String],
        stale: impl FnOnce() -> bool,
    ) -> Option<&'static str> {
        if restart.iter().any(|p| self.changed.contains(p)) || stale() {
            Some("restart")
        } else if reload.iter().any(|p| self.changed.contains(p)) {
            Some("reload")
        } else {
            None
        }
    }

    fn remove_unit(&mut self, system: &impl System, unit: &str) -> Result<bool, String> {
        let path = format!("/etc/systemd/system/{unit}");
        let stopped = stop_and_disable(system, unit)
            .map_err(host_error)?
            .changed();
        if !system.path(&path).exists() {
            return Ok(stopped);
        }
        orbit_host::file_ensure(
            system,
            FileEnsure::Absent {
                path,
                recursive: false,
            },
        )
        .map_err(host_error)?;
        reload_manager(system)?;
        Ok(true)
    }
}

/// Stops and disables `unit` through `orbit-host`'s `unit_ensure`, which fails at the first command or read-back that fails.
fn stop_and_disable(
    system: &impl System,
    unit: &str,
) -> Result<orbit_host::Changes, orbit_host::Failure> {
    orbit_host::unit_ensure(
        system,
        &UnitEnsure {
            unit: unit.into(),
            enabled: false,
            state: UnitState::Stopped,
            budget_ms: 60_000,
        },
    )
}

/// [`Step::DisableStockUnit`]: stops and disables a distribution unit at best effort, leaving its unit files; answers
/// whether a disable or stop took effect.
///
/// `unit_ensure` converges the unit first. When it fails, the disable and the stop stay independent: each one it did not
/// send runs once, when systemd still reports the unit enabled or active, so a failed disable, read or load state never
/// leaves the daemon running. A mutation `unit_ensure` sent is never repeated. Failures are logged, never returned.
fn disable_stock_unit(system: &impl System, unit: &str) -> bool {
    let watched = Watched {
        system,
        seen: RefCell::default(),
    };
    let failure = match stop_and_disable(&watched, unit) {
        Ok(changes) => return changes.changed(),
        Err(failure) => failure,
    };
    let error = orbit_redact::redact_tail(&failure.detail, 5);
    tracing::warn!(unit, code = failure.code, %error, "stock unit not stopped and disabled");
    if failure.code == "host.input_invalid" {
        // The name never reached systemctl; nothing below may send it.
        return false;
    }
    let seen = watched.seen.into_inner();
    // `unit_ensure` disables only an enabled unit, so an accepted disable changed it.
    let disabled = seen
        .disable
        .unwrap_or_else(|| StockAction::Disable.run_if_needed(system, unit));
    // It stops a present unit even when stopped; only stopping one the first read found running changes it.
    let stopped = match seen.stop {
        Some(accepted) => accepted && seen.running_before,
        None => StockAction::Stop.run_if_needed(system, unit),
    };
    disabled || stopped
}

/// What `unit_ensure` sent to systemd for a stock unit, as the [`System`] it ran on saw it.
#[derive(Debug, Default)]
struct Seen {
    /// Whether the first `systemctl show` reported the unit in any state but inactive or failed.
    running_before: bool,
    /// Whether systemd accepted the `disable`; `None` when none was sent.
    disable: Option<bool>,
    /// Whether systemd accepted the `stop`; `None` when none was sent.
    stop: Option<bool>,
}

/// A [`System`] that records into [`Seen`] each `systemctl` mutation and the first read of a unit.
struct Watched<'sys, S> {
    system: &'sys S,
    seen: RefCell<Seen>,
}

impl<S: System> System for Watched<'_, S> {
    fn root(&self) -> &Path {
        self.system.root()
    }

    fn change(&self, seconds: u32, argv: &[String]) -> Result<String, String> {
        self.system.change(seconds, argv)
    }

    fn run_clean(&self, limit: Duration, argv: &[String]) -> Result<String, String> {
        self.system.run_clean(limit, argv)
    }

    fn run_for(&self, limit: Duration, argv: &[String]) -> Result<orbit_host::Exit, String> {
        let exit = self.system.run_for(limit, argv);
        let accepted = exit.as_ref().is_ok_and(orbit_host::Exit::success);
        let mut seen = self.seen.borrow_mut();
        match argv.get(1).map(String::as_str) {
            Some("disable") => seen.disable = Some(accepted),
            Some("stop") => seen.stop = Some(accepted),
            Some("show") if accepted && seen.disable.is_none() && seen.stop.is_none() => {
                let shown = exit
                    .as_ref()
                    .map(orbit_host::Exit::stdout)
                    .unwrap_or_default();
                seen.running_before = shown.lines().any(|line| {
                    line.strip_prefix("ActiveState=")
                        .is_some_and(|state| !matches!(state.trim(), "inactive" | "failed"))
                });
            }
            _ => {}
        }
        exit
    }

    fn now(&self) -> Instant {
        self.system.now()
    }
}

/// Each `systemctl` query or change of a stock unit after `unit_ensure` failed, as long as `unit_ensure`'s own budget.
const STOCK_LIMIT: Duration = Duration::from_secs(60);

/// A change to a stock unit that `unit_ensure` did not send before it failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StockAction {
    Disable,
    Stop,
}

impl StockAction {
    /// The `systemctl` query that tells whether the unit still needs this change.
    fn query(self) -> &'static str {
        match self {
            Self::Disable => "is-enabled",
            Self::Stop => "is-active",
        }
    }

    fn verb(self) -> &'static str {
        match self {
            Self::Disable => "disable",
            Self::Stop => "stop",
        }
    }

    /// Whether the query's answer, which it prints whatever its exit code, says the change is needed.
    fn needed(self, answer: &str) -> bool {
        match self {
            Self::Disable => matches!(answer, "enabled" | "enabled-runtime"),
            Self::Stop => matches!(
                answer,
                "active" | "reloading" | "activating" | "deactivating" | "refreshing"
            ),
        }
    }

    /// Queries `unit` and makes this change once when systemd reports it needed; answers whether it took effect.
    fn run_if_needed(self, system: &impl System, unit: &str) -> bool {
        let Some(answer) = stock_systemctl(system, self.query(), unit) else {
            return false;
        };
        if !self.needed(answer.stdout().trim()) {
            return false;
        }
        match stock_systemctl(system, self.verb(), unit) {
            Some(exit) if exit.success() => true,
            Some(exit) => {
                let error = orbit_redact::redact_tail(&exit.stderr(), 5);
                tracing::warn!(unit, verb = self.verb(), %error, "stock unit change failed");
                false
            }
            None => false,
        }
    }
}

/// Runs `systemctl <verb> -- <unit>` within [`STOCK_LIMIT`]; `None`, logged, when it could not start or ran out of time.
fn stock_systemctl(system: &impl System, verb: &str, unit: &str) -> Option<orbit_host::Exit> {
    let argv = ["/usr/bin/systemctl", verb, "--", unit].map(String::from);
    match system.run_for(STOCK_LIMIT, &argv) {
        Ok(exit) if matches!(exit.code, Some(orbit_host::TIMED_OUT | 137) | None) => {
            tracing::warn!(unit, verb, "systemctl did not finish");
            None
        }
        Ok(exit) => Some(exit),
        Err(error) => {
            let error = orbit_redact::redact_tail(&error, 5);
            tracing::warn!(unit, verb, %error, "systemctl did not start");
            None
        }
    }
}

fn install_prerequisites(
    missing: &[&str],
    mut apt: impl FnMut(&[&str]) -> Result<Output, String>,
) -> Result<(), ActionError> {
    let mut args = vec![
        "install",
        "--no-upgrade",
        "--no-install-recommends",
        "--no-remove",
        "--",
    ];
    args.extend_from_slice(missing);
    let mut simulate = vec!["--simulate"];
    simulate.extend_from_slice(&args);
    check_prerequisite_install(apt(&simulate)?)?;
    let mut install = vec!["-y", "-q"];
    install.extend_from_slice(&args);
    check_prerequisite_install(apt(&install)?)
}

fn check_prerequisite_install(output: Output) -> Result<(), ActionError> {
    let stdout = String::from_utf8_lossy(&output.stdout);
    if let Some(package) = stdout
        .lines()
        .find_map(|line| line.strip_prefix("Remv ")?.split_whitespace().next())
    {
        return Err(prerequisites::conflict(format_args!(
            "install would remove {package}"
        )));
    }
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = format!("{stdout}\n{stderr}");
        if [
            "remove is disabled",
            "would be removed",
            "Conflicts:",
            "Breaks:",
            "held broken packages",
        ]
        .iter()
        .any(|reason| detail.contains(reason))
        {
            return Err(prerequisites::conflict(orbit_redact::redact_tail(
                &detail, 5,
            )));
        }
    }
    command_result("apt-get install", output)?;
    Ok(())
}

/// Installs or keeps the pinned release Tool, as `tool.install` does for the `release` manager. Answers its link and
/// whether it changed.
fn release(
    prefix: &str,
    package: &str,
    version: &str,
    artifact: &super::pins::Artifact,
    source: &str,
) -> Result<(String, bool), ActionError> {
    use crate::executor::processes::check::Clock;
    use orbit_agent_tools::{
        ToolInput,
        apt::{Apt, Kind},
        release,
    };
    let input = ToolInput {
        id: None,
        manager: "release".into(),
        package: package.into(),
        desired_version: Some(version.into()),
        version_constraint: None,
        // The role owns the Tool: it installed it, and a later run updates it to the pin.
        package_owned: true,
        repository: None,
        repository_packages: Vec::new(),
        previous_repository: None,
        repository_changed: false,
        processes: Vec::new(),
        release: Some(release::ReleaseInput {
            url: artifact.url.into(),
            sha256: artifact.sha256.into(),
            source: source.into(),
            unit: None,
            manifest: None,
        }),
    };
    let system = orbit_host::NodeSystem::new();
    let checks = NoProcesses(Clock::new());
    let apt = Apt {
        system: &system,
        root: "/".into(),
        prefix: prefix.to_owned(),
        checks: &checks,
        // A release write checks no apt reservation; the role installs its own Tool.
        reserved: Default::default(),
    };
    let answer =
        release::write(&apt, Kind::Converge, &input).map_err(prerequisites::release_error)?;
    let link = answer["path"].as_str().unwrap_or_default().to_owned();
    Ok((link, answer["outcome"] == "applied"))
}

/// A role's release Tool has no Processes to restart after a write: its unit is a role step.
struct NoProcesses(crate::executor::processes::check::Clock);

impl orbit_agent_tools::Checks for NoProcesses {
    fn targets(
        &self,
        processes: &[crate::executor::processes::check::Dependent],
    ) -> Result<
        Vec<Box<dyn crate::executor::processes::check::Checked + '_>>,
        orbit_agent_tools::ToolError,
    > {
        debug_assert!(processes.is_empty());
        Ok(Vec::new())
    }
    fn wait(&self) -> &dyn crate::executor::processes::check::Wait {
        &self.0
    }
    fn timing(&self) -> crate::executor::processes::check::Timing {
        crate::executor::processes::check::Timing::DEFAULT
    }
}

/// Whether `path` lies in a unit's drop-in folder (`/etc/systemd/system/<unit>.d/`).
/// The unit a drop-in at `path` belongs to: `docker.service` for `/etc/systemd/system/docker.service.d/x.conf`.
fn drop_in_unit(path: &str) -> Option<&str> {
    Path::new(path)
        .parent()?
        .file_name()?
        .to_str()?
        .strip_suffix(".d")
}

/// Whether a drop-in step reloads systemd: when it wrote the drop-in, or when systemd holds an older copy of the unit
/// (`NeedDaemonReload`) though the drop-in matches. Reloaded here, the unit's own `Service` step later finds it current
/// and does not restart it for that.
fn drop_in_reloads(
    changed: bool,
    path: &str,
    read: impl FnOnce(&str) -> Option<super::check::Unit>,
) -> bool {
    changed
        || drop_in_unit(path)
            .and_then(read)
            .is_some_and(|unit| unit.need_reload)
}

fn is_drop_in(path: &str) -> bool {
    path.strip_prefix("/etc/systemd/system/")
        .and_then(|rest| rest.split_once('/'))
        .is_some_and(|(folder, _)| folder.ends_with(".d"))
}

/// The line a [`Step::Sysctl`] file holds.
pub(super) fn sysctl_line(key: &str, value: &str) -> String {
    format!("{key} = {value}\n")
}

/// The running kernel's value of `key` (`net.ipv4.ip_nonlocal_bind` reads `/proc/sys/net/ipv4/ip_nonlocal_bind`), or
/// `None` when the kernel has no such setting.
pub(super) fn sysctl_live(key: &str) -> Option<String> {
    fs::read_to_string(Path::new("/proc/sys").join(key.replace('.', "/")))
        .ok()
        .map(|v| v.trim().to_owned())
}

/// systemd has loaded the unit files on disk (`daemon-reload` once when a unit needs it).
pub(super) fn manager() -> Result<(), String> {
    reload_manager(&NodeSystem::new())
}

fn reload_manager(system: &impl System) -> Result<(), String> {
    orbit_host::manager_ensure(system, &ManagerEnsure { budget_ms: 60_000 })
        .map(drop)
        .map_err(host_error)
}

fn exists_user(name: &str) -> bool {
    crate::executor::accounts::uid(name).is_ok()
}

pub(super) fn user(name: &str, home: &str) -> Result<bool, String> {
    if exists_user(name) {
        return Ok(false);
    }
    command(&[
        "useradd",
        "--system",
        "--user-group",
        "--home-dir",
        home,
        "--no-create-home",
        "--shell",
        "/usr/sbin/nologin",
        name,
    ])?;
    Ok(true)
}

/// Removes what is in the folder at `path`, never the folder and never through a link in its place. Answers whether
/// anything went.
fn clear_folder(path: &Path) -> std::io::Result<bool> {
    let gone = |result: std::io::Result<()>| match result {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => result,
    };
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => return Err(std::io::ErrorKind::NotADirectory.into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    }
    let mut changed = false;
    for entry in fs::read_dir(path)? {
        let entry = entry?;
        changed = true;
        gone(if entry.file_type()?.is_dir() {
            fs::remove_dir_all(entry.path())
        } else {
            fs::remove_file(entry.path())
        })?;
    }
    Ok(changed)
}

fn remove_user(system: &impl System, name: &str, uid: u32) -> Result<(), String> {
    let uid = uid.to_string();
    let wait = system.exec(10, &["pidwait", "--uid", &uid].map(str::to_owned), None)?;
    if !matches!(wait.code, Some(0 | 1 | 124)) {
        return Err(format!("pidwait failed with status {:?}", wait.code));
    }
    // pidwait waits on its initial snapshot. Check for processes still present before deletion.
    let check = system.exec(5, &["pgrep", "--uid", &uid].map(str::to_owned), None)?;
    match check.code {
        Some(1) => {}
        Some(0) => return Err(format!("processes still running as {name}")),
        code => return Err(format!("pgrep failed with status {code:?}")),
    }
    system
        .change(60, &["userdel".into(), "--".into(), name.into()])
        .map(drop)
        .map_err(|stderr| format!("userdel: {}", orbit_redact::redact_tail(&stderr, 5)))
}

/// Writes `content` with its owner and mode when any of them differs. `check` runs first on a staged copy beside the
/// file (`{}` is its path), with the same owner and mode, and a failed check leaves the file as it was.
pub(super) fn write_file(
    o: &Owned,
    content: &[u8],
    check: Option<&[String]>,
) -> Result<bool, String> {
    let write = |path| {
        ensure(FileEnsure::File {
            path,
            content,
            owner: owner(o),
        })
    };

    if let Some(check) = check {
        let staged = format!("{}.new", o.path);
        write(staged.clone())?;
        let argv: Vec<String> = check.iter().map(|a| a.replace("{}", &staged)).collect();
        let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
        let checked = command(&argv);
        ensure(FileEnsure::Absent {
            path: staged,
            recursive: false,
        })?;
        checked.map_err(|err| format!("check failed: {err}"))?;
    }
    write(o.path.clone())
}

fn link(path: &str, target: &str) -> Result<bool, String> {
    ensure(FileEnsure::Link {
        path: path.into(),
        target: target.into(),
        user: "root".into(),
        group: "root".into(),
    })
}

/// Verifies `path` (`/etc/os-release`) names Ubuntu on one of `releases` without sourcing shell
/// content (ported from `apps/agent/src/commands/role_prerequisites.rs`, failing with
/// `role.os_unsupported`).
pub(super) fn check_os_release(path: &Path, releases: &[String]) -> Result<(), String> {
    let release = fs::read_to_string(path)
        .ok()
        .and_then(|text| crate::executor::node_setup::os_release::parse(&text).ok());
    match release {
        Some(r) if r.id == "ubuntu" && releases.contains(&r.codename) => Ok(()),
        Some(r) => Err(format!(
            "role.os_unsupported: Node operating system [{}/{}] is not supported.",
            r.id, r.codename
        )),
        None => Err(
            "role.os_unsupported: Node operating system [unknown/unknown] is not supported."
                .to_owned(),
        ),
    }
}

/// How long one pinned download may take.
/// Installs a checked artifact beside the destination, then renames it into place.
pub(super) fn fetch(url: &str, sha256: &str, dest: &Path) -> Result<bool, String> {
    use orbit_agent_tools::agent_install::runtime::sha256_file;
    use orbit_host::download::{Download, Transport};

    if sha256_file(dest).is_ok_and(|found| found == sha256) {
        return Ok(false);
    }
    let folder = dest.parent().ok_or("download destination has no parent")?;
    fs::create_dir_all(folder).map_err(|error| format!("create {}: {error}", folder.display()))?;
    let part = folder.join(format!(".download-{}", uuid::Uuid::new_v4()));
    orbit_host::download::fetch(
        &Download {
            url,
            timeout: std::time::Duration::from_secs(900),
            max_bytes: 512 * 1024 * 1024,
            transport: Transport::Https,
        },
        &part,
    )?;
    let result = (|| {
        let found = sha256_file(&part).map_err(|error| format!("read artifact: {error}"))?;
        if found != sha256 {
            return Err("downloaded artifact checksum mismatch".into());
        }
        // Cached artifacts may be read by the development user's runtime.
        fs::set_permissions(&part, std::os::unix::fs::PermissionsExt::from_mode(0o644))
            .map_err(|error| format!("set artifact mode: {error}"))?;
        fs::rename(&part, dest).map_err(|error| format!("publish artifact: {error}"))?;
        Ok(true)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&part);
    }
    result
}

/// Downloads a dynamic Conn Server archive with exact byte-cap and SHA-256 verification.
///
/// Skips download if `<root>/conn-server/<id>` is already installed and valid, or if `dest`
/// already holds the exact verified archive (`len == bytes` and `sha256` matches). Never logs
/// or echoes `url` (or its query string) in errors.
pub(in crate::executor) fn fetch_conn_server(
    root: &Path,
    id: &str,
    sha256: &str,
    bytes: u64,
    url: Option<&str>,
    dest: &Path,
) -> Result<bool, String> {
    fetch_conn_server_with(
        root,
        id,
        sha256,
        bytes,
        url,
        dest,
        orbit_host::download::Transport::Https,
    )
}

fn fetch_conn_server_with(
    root: &Path,
    id: &str,
    sha256: &str,
    bytes: u64,
    url: Option<&str>,
    dest: &Path,
    transport: orbit_host::download::Transport,
) -> Result<bool, String> {
    use orbit_agent_tools::agent_install::runtime::sha256_file;
    use orbit_host::download::{Download, Transport};

    if super::runtime::conn_server_installed(root, id) {
        return Ok(false);
    }
    if fs::symlink_metadata(dest).is_ok_and(|meta| meta.is_file() && meta.len() == bytes)
        && sha256_file(dest).is_ok_and(|found| found == sha256)
    {
        return Ok(false);
    }
    if bytes == 0 || bytes > orbit_proto::conn_server::MAX_CONN_SERVER_BYTES {
        return Err(format!(
            "invalid Conn Server {id} byte size {bytes} (limit {})",
            orbit_proto::conn_server::MAX_CONN_SERVER_BYTES
        ));
    }
    let Some(url) = url else {
        return Err(format!(
            "Conn Server {id} archive is not installed or cached and no download URL was provided"
        ));
    };
    if matches!(transport, Transport::Https) {
        orbit_proto::conn_server::validate_url(url).map_err(str::to_owned)?;
    }
    let folder = dest.parent().ok_or("download destination has no parent")?;
    fs::create_dir_all(folder).map_err(|error| format!("create {}: {error}", folder.display()))?;
    let part = folder.join(format!(".download-{}", uuid::Uuid::new_v4()));
    orbit_host::download::fetch(
        &Download {
            url,
            timeout: std::time::Duration::from_secs(900),
            max_bytes: bytes,
            transport,
        },
        &part,
    )
    .map_err(|error| orbit_redact::redact_credentials(&error))?;
    let result = (|| {
        let actual_bytes = fs::metadata(&part)
            .map_err(|error| format!("stat Conn Server artifact: {error}"))?
            .len();
        if actual_bytes != bytes {
            return Err(format!(
                "downloaded Conn Server artifact size mismatch: got {actual_bytes} bytes, expected {bytes}"
            ));
        }
        let found =
            sha256_file(&part).map_err(|error| format!("read Conn Server artifact: {error}"))?;
        if found != sha256 {
            return Err("downloaded Conn Server artifact checksum mismatch".into());
        }
        fs::set_permissions(&part, std::os::unix::fs::PermissionsExt::from_mode(0o644))
            .map_err(|error| format!("set Conn Server artifact mode: {error}"))?;
        fs::rename(&part, dest)
            .map_err(|error| format!("publish Conn Server artifact: {error}"))?;
        Ok(true)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&part);
    }
    result
}

fn wait_http(url: &str, secs: u32) -> Result<(), String> {
    let deadline = Instant::now() + Duration::from_secs(secs.into());
    loop {
        // Any HTTP answer counts, as in Orbit's Reverb wait; curl fails only without one.
        if succeeds(&[
            "curl",
            "--noproxy",
            "*",
            "-s",
            "-o",
            "/dev/null",
            "-m",
            "2",
            url,
        ]) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!("no answer within {secs}s"));
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// One role command's bound: package installs wait up to 300 s for the dpkg lock before they download and unpack.
const COMMAND_LIMIT: Duration = Duration::from_secs(30 * 60);

fn succeeds(argv: &[&str]) -> bool {
    let Some(mut command) = orbit_command::BoundedCommand::from_argv(argv, COMMAND_LIMIT) else {
        return false;
    };
    command.discard_stdout().discard_stderr();
    command.run().is_ok_and(|out| out.success())
}

pub(in crate::executor) fn command(argv: &[&str]) -> Result<String, String> {
    command_env(argv, &[])
}

/// Runs a command and returns its stdout. On failure the error carries the program name and
/// the tail of its stderr; arguments stay out of it.
pub(super) fn command_env(argv: &[&str], env: &[(&str, &str)]) -> Result<String, String> {
    command_result(argv[0], command_output(argv, env)?)
}

/// Runs a command through `orbit-command`: a process group killed whole at [`COMMAND_LIMIT`], and capped output.
fn command_output(argv: &[&str], env: &[(&str, &str)]) -> Result<Output, String> {
    let mut command =
        orbit_command::BoundedCommand::from_argv(argv, COMMAND_LIMIT).ok_or("no command")?;
    command.envs(env.iter().copied());
    let out = command.run().map_err(|e| format!("{}: {e}", argv[0]))?;
    Ok(Output {
        status: out.status,
        stdout: out.stdout,
        stderr: out.stderr,
    })
}

fn command_result(program: &str, out: Output) -> Result<String, String> {
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
    }
    let tail = orbit_redact::redact_tail(&String::from_utf8_lossy(&out.stderr), 5);
    Err(format!("{program} exited with {}: {tail}", out.status))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::VecDeque;

    struct RemovalHost<'a> {
        root: &'a Path,
        unit: &'static str,
        replies: RefCell<VecDeque<(&'static str, i32, &'static str)>>,
    }

    impl RemovalHost<'_> {
        fn answer(&self, command: &str) -> orbit_host::Exit {
            let (expected, code, stdout) = self.replies.borrow_mut().pop_front().unwrap();
            assert_eq!(command, expected);
            orbit_host::Exit {
                code: Some(code),
                stdout: stdout.as_bytes().to_vec(),
                ..Default::default()
            }
        }
    }

    impl System for RemovalHost<'_> {
        fn root(&self) -> &Path {
            self.root
        }

        fn change(&self, _: u32, argv: &[String]) -> Result<String, String> {
            assert_eq!(argv, ["userdel", "--", "orbit-test"]);
            Ok(self.answer(&argv[0]).stdout())
        }

        fn run_clean(&self, _: Duration, argv: &[String]) -> Result<String, String> {
            Err(format!("unexpected command {argv:?}"))
        }

        fn run_for(&self, _: Duration, argv: &[String]) -> Result<orbit_host::Exit, String> {
            assert_eq!(argv.last().map(String::as_str), Some(self.unit));
            Ok(self.answer(&argv[1]))
        }

        fn exec(
            &self,
            secs: u32,
            argv: &[String],
            _: Option<&[u8]>,
        ) -> Result<orbit_host::Exit, String> {
            assert!(secs > 0);
            assert_eq!(argv[1..], ["--uid", "1234"]);
            Ok(self.answer(&argv[0]))
        }
    }

    #[test]
    fn remove_unit_stops_a_loaded_service_without_its_unit_file() {
        let dir = tempfile::tempdir().unwrap();
        let system = RemovalHost {
            root: dir.path(),
            unit: "orbit-test.service",
            replies: RefCell::new(VecDeque::from([
                ("show", 0, "LoadState=loaded\nActiveState=active\n"),
                ("stop", 0, ""),
                ("show", 0, "LoadState=not-found\nActiveState=inactive\n"),
            ])),
        };
        assert_eq!(
            Run::default().remove_unit(&system, "orbit-test.service"),
            Ok(true)
        );
        assert!(system.replies.borrow().is_empty());
    }

    /// `systemctl show` as `unit_ensure` reads it: load state, unit file state and activity.
    fn shown(load: &str, file: &str, active: &str) -> &'static str {
        let text = format!(
            "LoadState={load}\nUnitFileState={file}\nActiveState={active}\nJob=\nControlGroup=\n"
        );
        Box::leak(text.into_boxed_str())
    }

    /// Runs the stock step against `replies` (command, exit code, output) and checks every reply was used.
    fn stock(root: &Path, replies: &[(&'static str, i32, &'static str)]) -> bool {
        let system = RemovalHost {
            root,
            unit: "varnish.service",
            replies: RefCell::new(replies.iter().copied().collect()),
        };
        let changed = disable_stock_unit(&system, "varnish.service");
        assert!(system.replies.borrow().is_empty(), "unused replies");
        changed
    }

    #[test]
    fn stock_unit_is_stopped_and_disabled_and_a_repeat_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let off = shown("loaded", "disabled", "inactive");
        // Enabled and running, as apt's postinst leaves it.
        let first = [
            ("show", 0, shown("loaded", "enabled", "active")),
            ("disable", 0, ""),
            ("stop", 0, ""),
            ("show", 0, off),
        ];
        assert!(stock(dir.path(), &first));
        // The repeat stops nothing new: a synchronous stop of a present unit is not a change.
        let repeat = [("show", 0, off), ("stop", 0, ""), ("show", 0, off)];
        assert!(!stock(dir.path(), &repeat));
        // Disabled but still running only stops.
        let active = [
            ("show", 0, shown("loaded", "disabled", "active")),
            ("stop", 0, ""),
            ("show", 0, off),
        ];
        assert!(stock(dir.path(), &active));
    }

    #[test]
    fn missing_static_and_masked_stock_units_change_only_what_runs() {
        let dir = tempfile::tempdir().unwrap();
        // No varnish.service at all: one read, no command.
        let missing = shown("not-found", "", "inactive");
        assert!(!stock(
            dir.path(),
            &[("show", 0, missing), ("show", 0, missing)]
        ));
        // A static unit cannot be disabled: it is only stopped, and a stopped one is unchanged.
        let still = shown("loaded", "static", "inactive");
        assert!(stock(
            dir.path(),
            &[
                ("show", 0, shown("loaded", "static", "active")),
                ("stop", 0, ""),
                ("show", 0, still),
            ]
        ));
        assert!(!stock(
            dir.path(),
            &[("show", 0, still), ("stop", 0, ""), ("show", 0, still),]
        ));
        let masked = shown("masked", "masked", "inactive");
        assert!(!stock(
            dir.path(),
            &[("show", 0, masked), ("stop", 0, ""), ("show", 0, masked),]
        ));
    }

    /// A failed disable still stops a running stock unit, and the failed disable is not sent again.
    #[test]
    fn a_failed_stock_disable_still_stops_the_unit() {
        let dir = tempfile::tempdir().unwrap();
        let on = shown("loaded", "enabled", "active");
        assert!(stock(
            dir.path(),
            &[
                ("show", 0, on),
                ("disable", 1, ""),
                ("is-active", 0, "active\n"),
                ("stop", 0, ""),
            ]
        ));
        // Neither took effect: the stop failed too.
        assert!(!stock(
            dir.path(),
            &[
                ("show", 0, on),
                ("disable", 1, ""),
                ("is-active", 0, "active\n"),
                ("stop", 1, ""),
            ]
        ));
        // Already stopped: only the disable was needed, and it failed.
        assert!(!stock(
            dir.path(),
            &[
                ("show", 0, on),
                ("disable", 1, ""),
                ("is-active", 3, "inactive\n"),
            ]
        ));
    }

    /// A failed first read or a load state `unit_ensure` refuses sends neither change, so each runs when still needed.
    #[test]
    fn an_unread_stock_unit_is_still_disabled_and_stopped() {
        let dir = tempfile::tempdir().unwrap();
        for first in [
            ("show", 1, ""),
            ("show", 0, shown("bad-setting", "enabled", "active")),
        ] {
            assert!(stock(
                dir.path(),
                &[
                    first,
                    ("is-enabled", 0, "enabled\n"),
                    ("disable", 0, ""),
                    ("is-active", 0, "active\n"),
                    ("stop", 0, ""),
                ]
            ));
            // The disable fails; the stop still runs and takes effect.
            assert!(stock(
                dir.path(),
                &[
                    first,
                    ("is-enabled", 0, "enabled\n"),
                    ("disable", 1, ""),
                    ("is-active", 0, "active\n"),
                    ("stop", 0, ""),
                ]
            ));
            // Already off: queries only.
            assert!(!stock(
                dir.path(),
                &[
                    first,
                    ("is-enabled", 1, "disabled\n"),
                    ("is-active", 3, "inactive\n"),
                ]
            ));
            // A static unit is not disabled; an unanswered query changes nothing.
            assert!(!stock(
                dir.path(),
                &[first, ("is-enabled", 0, "static\n"), ("is-active", 124, ""),]
            ));
        }
    }

    /// Once `unit_ensure` sent both changes, a later failure sends nothing more and counts only what took effect.
    #[test]
    fn a_stock_unit_failure_after_both_changes_counts_what_took_effect() {
        let dir = tempfile::tempdir().unwrap();
        let on = shown("loaded", "enabled", "active");
        // Disabled, then the stop failed: the disable took effect.
        assert!(stock(
            dir.path(),
            &[("show", 0, on), ("disable", 0, ""), ("stop", 1, "")]
        ));
        // Both answered, but systemd still runs it.
        assert!(stock(
            dir.path(),
            &[
                ("show", 0, on),
                ("disable", 0, ""),
                ("stop", 0, ""),
                ("show", 0, shown("loaded", "disabled", "active")),
            ]
        ));
        // Stopped a running, disabled unit, then the read-back failed: the stop took effect.
        assert!(stock(
            dir.path(),
            &[
                ("show", 0, shown("loaded", "disabled", "active")),
                ("stop", 0, ""),
                ("show", 1, ""),
                ("is-enabled", 1, "disabled\n"),
            ]
        ));
        // Stopping an already stopped unit changes nothing, even when the read-back fails or the stop does.
        let off = shown("loaded", "disabled", "inactive");
        for stop in [0, 1] {
            let read_back: &[_] = if stop == 0 { &[("show", 1, "")] } else { &[] };
            let replies: Vec<_> = [("show", 0, off), ("stop", stop, "")]
                .into_iter()
                .chain(read_back.iter().copied())
                .chain([("is-enabled", 1, "disabled\n")])
                .collect();
            assert!(!stock(dir.path(), &replies), "stop exit {stop}");
        }
    }

    /// `RemoveUnit` keeps `unit_ensure`'s strict failure: a failed disable fails the removal and nothing else runs.
    #[test]
    fn remove_unit_fails_when_the_disable_fails() {
        let dir = tempfile::tempdir().unwrap();
        let system = RemovalHost {
            root: dir.path(),
            unit: "orbit-test.service",
            replies: RefCell::new(VecDeque::from([
                ("show", 0, shown("loaded", "enabled", "active")),
                ("disable", 1, ""),
            ])),
        };
        let removed = Run::default().remove_unit(&system, "orbit-test.service");
        assert!(removed.is_err_and(|error| error.starts_with("unit.ensure_failed")));
        assert!(system.replies.borrow().is_empty());
    }

    /// The distribution's unit file, an administrator's full override and a drop-in all stay; nothing reloads systemd.
    #[test]
    fn a_stock_unit_keeps_its_unit_files_and_overrides() {
        let dir = tempfile::tempdir().unwrap();
        let files = [
            "usr/lib/systemd/system/varnish.service",
            "etc/systemd/system/varnish.service",
            "etc/systemd/system/varnish.service.d/override.conf",
        ];
        for file in files {
            let path = dir.path().join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, file).unwrap();
        }
        // No `daemon-reload` reply: the double panics on any command not listed.
        assert!(stock(
            dir.path(),
            &[
                ("show", 0, shown("loaded", "enabled", "active")),
                ("disable", 0, ""),
                ("stop", 0, ""),
                ("show", 0, shown("loaded", "disabled", "inactive")),
            ]
        ));
        // Nor on the path that follows a failed read.
        assert!(stock(
            dir.path(),
            &[
                ("show", 1, ""),
                ("is-enabled", 0, "enabled\n"),
                ("disable", 0, ""),
                ("is-active", 0, "active\n"),
                ("stop", 0, ""),
            ]
        ));
        for file in files {
            assert_eq!(fs::read_to_string(dir.path().join(file)).unwrap(), file);
        }
    }

    /// Against the real systemd of a disposable machine, as root: `ORBIT_TEST_STOCK_UNIT=varnish.service`. Prints
    /// whether the step changed the unit.
    #[test]
    #[ignore = "stops and disables a real unit; run as root on a disposable machine"]
    fn a_real_stock_unit_is_stopped_and_disabled() {
        let unit =
            std::env::var("ORBIT_TEST_STOCK_UNIT").expect("ORBIT_TEST_STOCK_UNIT names the unit");
        let changed = disable_stock_unit(&NodeSystem::new(), &unit);
        println!("ORBIT_STOCK_UNIT {unit} changed={changed}");
    }

    #[test]
    fn clearing_a_folder_keeps_it_and_follows_no_link() {
        use std::os::unix::fs::{MetadataExt as _, symlink};
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("cache");
        let outside = dir.path().join("outside");
        for made in ["cache/.tmp", "cache/a/b", "outside"] {
            fs::create_dir_all(dir.path().join(made)).unwrap();
        }
        for file in ["cache/.quota.lock", "cache/a/b/entry", "outside/kept"] {
            fs::write(dir.path().join(file), "x").unwrap();
        }
        symlink(&outside, folder.join("link")).unwrap();
        let before = fs::metadata(&folder).unwrap().ino();
        let step = Step::ClearFolder {
            path: folder.to_str().unwrap().into(),
        };
        let mut run = Run::default();
        assert_eq!(run.step(&step), Ok(true));
        assert_eq!(run.step(&step), Ok(false));
        assert_eq!(fs::metadata(&folder).unwrap().ino(), before);
        assert_eq!(fs::read_dir(&folder).unwrap().count(), 0);
        assert!(outside.join("kept").exists());
        fs::remove_dir(&folder).unwrap();
        assert_eq!(run.step(&step), Ok(false));
        symlink(&outside, &folder).unwrap();
        assert!(run.step(&step).is_err());
        assert!(outside.join("kept").exists());
    }

    #[test]
    fn remove_user_deletes_only_after_its_processes_exit() {
        for remaining in [true, false] {
            let replies = if remaining {
                VecDeque::from([("pidwait", 124, ""), ("pgrep", 0, "42\n")])
            } else {
                VecDeque::from([("pidwait", 0, ""), ("pgrep", 1, ""), ("userdel", 0, "")])
            };
            let system = RemovalHost {
                root: Path::new("/"),
                unit: "orbit-test.service",
                replies: RefCell::new(replies),
            };
            let result = remove_user(&system, "orbit-test", 1234);
            assert_eq!(result.is_err(), remaining, "{result:?}");
            assert!(system.replies.borrow().is_empty());
        }
    }

    #[test]
    fn prerequisite_install_refuses_removals_in_the_apt_plan() {
        use std::os::unix::process::ExitStatusExt as _;

        let error = install_prerequisites(&["required"], |args| {
            assert!(
                args.contains(&"--simulate"),
                "must refuse before installing"
            );
            assert!(args.contains(&"--no-remove"), "{args:?}");
            Ok(Output {
                status: std::process::ExitStatus::from_raw(0),
                stdout: b"Remv external [1.0]\n".to_vec(),
                stderr: vec![],
            })
        })
        .unwrap_err();
        assert_eq!(error.code(), "role.prerequisite_conflict");
        assert!(error.message().contains("external"), "{error}");
    }

    #[test]
    fn a_drop_in_is_a_file_in_a_units_dot_d_folder() {
        assert!(is_drop_in(
            "/etc/systemd/system/docker.service.d/orbit-database.conf"
        ));
        assert!(!is_drop_in("/etc/systemd/system/docker.service"));
        assert!(!is_drop_in("/etc/sysctl.d/60-orbit-nonlocal-bind.conf"));
    }

    /// A drop-in that already matches still reloads systemd when the unit reports `NeedDaemonReload`, so the unit's
    /// `Service` step reads it current and never restarts Docker for it.
    #[test]
    fn a_matching_drop_in_reloads_a_unit_systemd_holds_stale() {
        let path = "/etc/systemd/system/docker.service.d/orbit-database.conf";
        assert_eq!(drop_in_unit(path), Some("docker.service"));
        let unit = |need_reload: bool| super::super::check::Unit {
            running: true,
            need_reload,
            started_us: 1,
            main_pid: None,
        };
        let mut asked = None;
        assert!(drop_in_reloads(false, path, |u| {
            asked = Some(u.to_owned());
            Some(unit(true))
        }));
        assert_eq!(asked.as_deref(), Some("docker.service"));
        assert!(!drop_in_reloads(false, path, |_| Some(unit(false))));
        assert!(!drop_in_reloads(false, path, |_| None));
        assert!(drop_in_reloads(true, path, |_| Some(unit(false))));
    }

    #[test]
    fn a_sysctl_key_reads_its_proc_file() {
        assert_eq!(
            sysctl_line("net.ipv4.ip_nonlocal_bind", "1"),
            "net.ipv4.ip_nonlocal_bind = 1\n"
        );
        assert_eq!(sysctl_live("kernel.ostype").as_deref(), Some("Linux"));
        assert_eq!(sysctl_live("kernel.no_such_setting"), None);
    }

    #[test]
    fn a_fetch_keeps_a_file_that_holds_its_digest_and_runs_no_download() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("cache/a.deb");
        fs::create_dir_all(dest.parent().unwrap()).unwrap();
        fs::write(&dest, b"pinned").unwrap();
        let digest = orbit_agent_tools::agent_install::runtime::sha256_file(&dest).unwrap();
        // The URL is never read: the file already holds the pin.
        assert_eq!(
            fetch("https://invalid.invalid/a.deb", &digest, &dest),
            Ok(false)
        );
        assert_eq!(fs::read(&dest).unwrap(), b"pinned");
    }

    #[test]
    fn a_fetch_takes_only_https_and_leaves_nothing_behind_on_a_failure() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.deb");
        fs::write(&source, b"local").unwrap();
        let dest = dir.path().join("cache/a.deb");
        let url = format!("file://{}", source.display());
        let err = fetch(&url, &"0".repeat(64), &dest).unwrap_err();
        assert_eq!(err, "invalid download URL");
        assert!(!dest.exists());
        assert_eq!(fs::read_dir(dest.parent().unwrap()).unwrap().count(), 0);
    }

    #[test]
    fn failed_command_redacts_pem_block_and_colored_token_before_tail() {
        let body = r#"
printf '%s\n' \
  '-----BEGIN PRIVATE KEY-----' \
  'KEY_LINE_1_SECRET' \
  'KEY_LINE_2_SECRET' \
  'KEY_LINE_3_SECRET' \
  'KEY_LINE_4_SECRET' \
  'KEY_LINE_5_SECRET' \
  'KEY_LINE_6_SECRET' \
  '-----END PRIVATE KEY-----' >&2
printf '\033[31mghp_0123456789abcdefghijABCDEFGHIJ\033[0m denied\n' >&2
exit 1
"#;
        let err = command(&["sh", "-c", body]).unwrap_err();
        assert!(err.starts_with("sh exited with "), "{err}");
        assert!(!err.contains("KEY_LINE_"), "{err}");
        assert!(!err.contains("ghp_"), "{err}");
        assert!(err.contains("[REDACTED]"), "{err}");
        assert!(err.contains("denied"), "{err}");
    }

    fn me() -> (String, String) {
        let id = |flag: &str| {
            let out = std::process::Command::new("id")
                .arg(flag)
                .output()
                .expect("id runs");
            String::from_utf8_lossy(&out.stdout).trim().to_owned()
        };
        (id("-un"), id("-gn"))
    }

    #[test]
    fn folders_files_and_removals_converge_through_host_and_repeat_unchanged() {
        let (user, group) = me();
        let dir = std::env::temp_dir().join(format!("orbit-roles-{}", std::process::id()));
        let dir = dir.to_str().unwrap().to_owned();
        let mut run = Run::default();
        let folder = Step::Dir(Owned::new(&dir, &user, &group, 0o750));
        assert_eq!(run.step(&folder), Ok(true));
        assert_eq!(run.step(&folder), Ok(false));
        let file = |content: &str, check: Option<Vec<String>>| Step::File {
            owned: Owned::new(format!("{dir}/site.conf"), &user, &group, 0o640),
            content: content.into(),
            check,
        };
        let check = Some(vec![
            "grep".to_owned(),
            "-q".to_owned(),
            "ok".to_owned(),
            "{}".to_owned(),
        ]);
        assert_eq!(run.step(&file("ok 1\n", check.clone())), Ok(true));
        assert_eq!(run.step(&file("ok 1\n", check.clone())), Ok(false));
        assert!(run.changed.contains(&format!("{dir}/site.conf")));
        // A failed check leaves the file and no staged copy.
        let err = run.step(&file("bad\n", check)).unwrap_err();
        assert!(err.message().contains("check failed"), "{err}");
        assert_eq!(
            fs::read_to_string(format!("{dir}/site.conf")).unwrap(),
            "ok 1\n"
        );
        assert!(!Path::new(&format!("{dir}/site.conf.new")).exists());
        let mode = std::os::unix::fs::PermissionsExt::mode(
            &fs::metadata(format!("{dir}/site.conf"))
                .unwrap()
                .permissions(),
        );
        assert_eq!(mode & 0o7777, 0o640);
        let remove = Step::Remove { path: dir.clone() };
        assert_eq!(run.step(&remove), Ok(true));
        assert_eq!(run.step(&remove), Ok(false));
    }

    /// The package file `deb` under its own digest. Nothing else can be downloaded in its place: a fetch of an absent
    /// file fails before it reaches the network.
    fn caddy_package(deb: &Path) -> super::super::runtime::Download {
        let digest = orbit_agent_tools::agent_install::runtime::sha256_file(deb)
            .unwrap_or_else(|_| "0".repeat(64));
        let dest = deb.to_str().unwrap().to_owned();
        super::super::runtime::Download::at("file:///absent", &digest, dest)
    }

    /// A Caddy binary the step takes out of the package marks exactly the path Caddy's service restarts on; a kept
    /// binary, a refused package or one that cannot be downloaded marks nothing.
    #[test]
    fn a_new_caddy_binary_marks_the_path_its_service_restarts_on() {
        use super::super::caddy::binary::tests::{caddy, deb, package};
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let versions = dir.join("opt/orbit/caddy");
        let binary = format!("{}/9.9.2/caddy", versions.display());
        let step = |deb: &Path| Step::CaddyBinary {
            package: caddy_package(deb),
            binary: binary.clone(),
            version: "9.9.2".into(),
        };
        let unit = "orbit-caddy.service";
        let restart = super::super::check::restart_paths(unit, std::slice::from_ref(&binary));
        let cache = dir.join("cache");
        fs::create_dir(&cache).unwrap();
        let good = deb(
            &cache,
            "caddy_9.9.2_linux_amd64.deb",
            &package(&caddy("9.9.2")),
        );
        let bad = deb(dir, "bad.deb", &package(&caddy("9.9.1")));

        let mut run = Run::default();
        let absent = run.step(&step(&dir.join("absent.deb"))).unwrap_err();
        assert_eq!(absent.message(), "invalid download URL");
        assert!(run.step(&step(&bad)).is_err());
        assert!(bad.is_file() && !Path::new(&binary).exists());
        assert_eq!(run.action(&restart, &[], || false), None);
        assert_eq!(run.step(&step(&good)), Ok(true));
        assert!(run.changed.contains(&binary));
        assert_eq!(run.action(&restart, &[], || false), Some("restart"));
        assert_eq!(describe(&step(&good)), format!("caddy binary {binary}"));

        // Once Caddy runs, the prune step deletes the package, unless this user cannot read every process.
        let prune = Step::CaddyPrune {
            versions_dir: versions.to_str().unwrap().to_owned(),
            keep_version: "9.9.2".into(),
            cache_dir: cache.to_str().unwrap().to_owned(),
        };
        let readable = super::super::proc_exes(Path::new("/proc")).is_ok();
        assert_eq!(run.step(&prune), Ok(readable));
        assert_eq!(good.exists(), !readable);
        let _ = fs::remove_file(&good);

        // A repeat needs no package and downloads none.
        let mut again = Run::default();
        assert_eq!(again.step(&step(&good)), Ok(false));
        assert_eq!(again.step(&prune), Ok(false));
        assert_eq!(again.action(&restart, &[], || false), None);
        assert!(!good.exists() && Path::new(&binary).is_file());
    }

    /// The pinned Caddy package through the runner beside a real systemd unit that runs its binary, as Caddy's role
    /// does: a fresh install starts it, a repeat leaves it alone, a binary that lost its execute bits is installed again
    /// and restarts it, a refused package leaves the binary and the running process alone, and a new version beside the
    /// previous one restarts it onto the new binary. Opt-in: set `ORBIT_TEST_CADDY_DEB` to the verified pinned `.deb`
    /// and run as root in a throwaway guest with systemd; it removes its unit and folder at the end.
    #[test]
    #[ignore = "needs root, systemd and the pinned package in ORBIT_TEST_CADDY_DEB; run in a throwaway guest"]
    fn the_real_pinned_caddy_binary_restarts_its_service_through_the_runner() {
        use std::os::unix::fs::PermissionsExt as _;
        let pin = super::super::pins::CADDY_VERSION;
        let unit = "orbit-caddy-binary-proof.service";
        let unit_path = format!("/etc/systemd/system/{unit}");
        let versions = "/opt/orbit-caddy-binary-proof/caddy";
        let config = "/opt/orbit-caddy-binary-proof/caddy.json";
        let binary = |version: &str| format!("{versions}/{version}/caddy");
        fs::create_dir_all(versions).unwrap();
        // A copy, so that the agent's user owns it.
        let deb = format!("{versions}/../pinned.deb");
        fs::copy(std::env::var("ORBIT_TEST_CADDY_DEB").unwrap(), &deb).unwrap();
        fs::write(config, r#"{"admin":{"disabled":true}}"#).unwrap();
        let unit_file = |runs: &str| Step::File {
            owned: Owned::root(unit_path.clone(), 0o644),
            content: format!(
                "[Service]\nExecStart={runs} run --config {config}\n\n[Install]\nWantedBy=multi-user.target\n"
            ),
            check: None,
        };
        let service = |runs: &str| Step::Service {
            unit: unit.into(),
            restart_when: vec![runs.into(), unit_path.clone()],
            reload_when: vec![],
        };
        let plan = |deb: &str| {
            vec![
                unit_file(&binary(pin)),
                Step::CaddyBinary {
                    package: caddy_package(Path::new(deb)),
                    binary: binary(pin),
                    version: pin.into(),
                },
                service(&binary(pin)),
            ]
        };
        let changed = |steps: &[Step]| -> Result<Vec<bool>, String> {
            Ok(run(steps)?
                .iter()
                .map(|s| s["changed"].as_bool().unwrap())
                .collect())
        };
        let pid = || {
            let out = std::process::Command::new("systemctl")
                .args(["show", "-p", "MainPID", "--value", unit])
                .output()
                .unwrap();
            let pid: u32 = String::from_utf8_lossy(&out.stdout).trim().parse().unwrap();
            assert_ne!(pid, 0, "{unit} runs");
            pid
        };
        // A unit is active from its fork, before systemd's executor has run the binary.
        let exe = |pid: u32| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            loop {
                let exe = fs::read_link(format!("/proc/{pid}/exe")).unwrap();
                if !exe.ends_with("systemd-executor") || std::time::Instant::now() > deadline {
                    return exe;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        };
        let strip =
            |path: &str| fs::set_permissions(path, fs::Permissions::from_mode(0o644)).unwrap();
        let started = std::time::Instant::now();

        assert_eq!(changed(&plan(&deb)), Ok(vec![true; 3]), "fresh");
        let fresh = pid();
        assert_eq!(exe(fresh), Path::new(&binary(pin)));
        assert_eq!(changed(&plan(&deb)), Ok(vec![false; 3]), "repeat");
        assert_eq!(pid(), fresh, "a repeat leaves Caddy running");

        strip(&binary(pin));
        assert_eq!(changed(&plan(&deb)), Ok(vec![false, true, true]), "retry");
        let retried = pid();
        assert_ne!(retried, fresh, "a new binary restarts Caddy");
        assert_eq!(exe(retried), Path::new(&binary(pin)));

        strip(&binary(pin));
        let bytes = fs::read(binary(pin)).unwrap();
        let cut = format!("{versions}/../cut.deb");
        fs::write(&cut, &fs::read(&deb).unwrap()[..4 * 1024 * 1024]).unwrap();
        let error = changed(&plan(&cut)).unwrap_err();
        eprintln!("refused: {error}");
        assert_eq!(fs::read(binary(pin)).unwrap(), bytes);
        assert_eq!(pid(), retried, "a refused package leaves Caddy running");
        assert_eq!(changed(&plan(&deb)), Ok(vec![false, true, true]), "recover");
        let recovered = pid();
        assert_ne!(recovered, retried);
        assert_eq!(exe(recovered), Path::new(&binary(pin)));

        // The pinned binary moved aside stands in for the previous pin, which Caddy runs before the upgrade.
        let previous = binary("0.0.1");
        fs::rename(format!("{versions}/{pin}"), format!("{versions}/0.0.1")).unwrap();
        assert_eq!(
            changed(&[unit_file(&previous), service(&previous)]),
            Ok(vec![true, true])
        );
        assert_eq!(exe(pid()), Path::new(&previous));
        assert_eq!(changed(&plan(&deb)), Ok(vec![true; 3]), "upgrade");
        let upgraded = pid();
        assert_eq!(exe(upgraded), Path::new(&binary(pin)));
        assert!(
            fs::symlink_metadata(&previous).unwrap().is_file(),
            "the previous version stays"
        );
        eprintln!(
            "fresh, repeat, retry, refusal, recovery and upgrade: {:?}",
            started.elapsed()
        );

        let installed = std::process::Command::new("dpkg-query")
            .args(["-W", "caddy"])
            .output()
            .unwrap();
        assert!(
            !installed.status.success(),
            "the caddy package is never installed"
        );
        assert_eq!(
            run(&[Step::RemoveUnit { unit: unit.into() }]).map(|r| r.len()),
            Ok(1)
        );
        fs::remove_dir_all("/opt/orbit-caddy-binary-proof").unwrap();
    }

    #[test]
    fn a_running_service_restarts_on_its_unit_or_binary_and_reloads_on_config_only() {
        let unit = "orbit-caddy.service";
        let restart =
            super::super::check::restart_paths(unit, &["/opt/orbit/caddy/2/caddy".into()]);
        let reload = ["/etc/orbit/caddy/Caddyfile".to_string()];
        let after = |paths: &[&str]| {
            let mut run = Run::default();
            for p in paths {
                run.mark(p, true);
            }
            run
        };
        let fresh = || false;
        assert_eq!(after(&[]).action(&restart, &reload, fresh), None);
        assert_eq!(
            after(&["/etc/orbit/caddy/Caddyfile"]).action(&restart, &reload, fresh),
            Some("reload")
        );
        // A new unit file or binary needs a restart, also when the Caddyfile changed with it.
        assert_eq!(
            after(&["/etc/systemd/system/orbit-caddy.service"]).action(&restart, &reload, fresh),
            Some("restart")
        );
        assert_eq!(
            after(&["/opt/orbit/caddy/2/caddy", "/etc/orbit/caddy/Caddyfile"])
                .action(&restart, &reload, fresh),
            Some("restart")
        );
        // A unit that started before the node changed restarts with nothing changed in this run.
        assert_eq!(
            after(&[]).action(&restart, &reload, || true),
            Some("restart")
        );
    }

    #[test]
    fn a_path_one_role_changes_restarts_a_later_role_in_the_same_run() {
        let (user, group) = me();
        let dir = tempfile::tempdir().unwrap();
        let current = format!("{}/current", dir.path().display());
        let reverb = [
            "/etc/systemd/system/orbit-websocket.service".to_string(),
            current.clone(),
        ];
        // One role's step changes the file at `current` (standing in for app-dev's link flip).
        let flip = Step::File {
            owned: Owned::new(current.clone(), &user, &group, 0o644),
            content: "v1\n".into(),
            check: None,
        };
        let mut run = Run::default();
        assert_eq!(run.step(&flip), Ok(true));
        // The later role's own step finds it in place, yet its service still restarts in the same run.
        assert_eq!(run.step(&flip), Ok(false));
        assert_eq!(run.action(&reverb, &[], || false), Some("restart"));
        // A run of its own (a separate role action) would not know.
        let mut alone = Run::default();
        assert_eq!(alone.step(&flip), Ok(false));
        assert_eq!(alone.action(&reverb, &[], || false), None);
    }

    #[test]
    fn os_release_check_admits_supported_ubuntu_and_refuses_others() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("os-release");
        let releases = vec!["resolute".to_owned()];

        // Missing file -> role.os_unsupported
        let err = check_os_release(&file, &releases).unwrap_err();
        assert!(err.starts_with("role.os_unsupported:"), "{err}");

        // Supported Ubuntu resolute -> Ok
        fs::write(&file, "ID=ubuntu\nVERSION_CODENAME=resolute\n").unwrap();
        assert_eq!(check_os_release(&file, &releases), Ok(()));

        // Unsupported Ubuntu release -> role.os_unsupported
        fs::write(&file, "ID=ubuntu\nVERSION_CODENAME=noble\n").unwrap();
        let err = check_os_release(&file, &releases).unwrap_err();
        assert_eq!(
            err,
            "role.os_unsupported: Node operating system [ubuntu/noble] is not supported."
        );

        // Non-Ubuntu distribution -> role.os_unsupported
        fs::write(&file, "ID=debian\nVERSION_CODENAME=resolute\n").unwrap();
        let err = check_os_release(&file, &releases).unwrap_err();
        assert_eq!(
            err,
            "role.os_unsupported: Node operating system [debian/resolute] is not supported."
        );

        // Malformed / shell injection -> role.os_unsupported
        fs::write(&file, "ID=ubuntu\nVERSION_CODENAME=$(id)\n").unwrap();
        let err = check_os_release(&file, &releases).unwrap_err();
        assert!(err.starts_with("role.os_unsupported:"), "{err}");
    }

    #[test]
    fn fetch_conn_server_skips_when_installed_or_cached_enforces_bytes_and_sha256_and_redacts_url()
    {
        use sha2::Digest as _;
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("opt/orbit-runtime");
        let dest = dir.path().join("cache/conn-server.tar.gz");
        let id = "a".repeat(40);
        let body = b"conn-server-archive-payload";
        let sha256: String = sha2::Sha256::digest(body)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        let bytes = body.len() as u64;

        // Helper serving one HTTP response on loopback.
        let serve = |payload: Vec<u8>| -> String {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(&stream);
                let mut req = String::new();
                while !req.ends_with("\r\n\r\n") {
                    if reader.read_line(&mut req).unwrap() == 0 {
                        break;
                    }
                }
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    payload.len()
                );
                stream.write_all(header.as_bytes()).unwrap();
                stream.write_all(&payload).unwrap();
            });
            format!("http://{addr}/conn-server.tar.gz?X-Amz-Signature=topsecret123")
        };

        // Plaintext HTTP rejected by production HTTPS-only fetch_conn_server, without echoing secret.
        let http_url = "http://s3.example.test/conn-server.tar.gz?X-Amz-Signature=topsecret123";
        let err = fetch_conn_server(&root, &id, &sha256, bytes, Some(http_url), &dest).unwrap_err();
        assert!(!err.contains("topsecret123"), "{err}");
        assert!(!dest.exists());

        // Oversized stream rejected by exact byte cap; temp file cleaned up.
        let oversized_url = serve(b"conn-server-archive-payload-EXTRA".to_vec());
        let err = fetch_conn_server_with(
            &root,
            &id,
            &sha256,
            bytes,
            Some(&oversized_url),
            &dest,
            orbit_host::download::Transport::HttpOrHttps,
        )
        .unwrap_err();
        assert!(err.contains("byte limit"), "{err}");
        assert!(!err.contains("topsecret123"), "{err}");
        assert!(!dest.exists());

        // Truncated stream rejected by exact size check.
        let short_url = serve(b"short".to_vec());
        let err = fetch_conn_server_with(
            &root,
            &id,
            &sha256,
            bytes,
            Some(&short_url),
            &dest,
            orbit_host::download::Transport::HttpOrHttps,
        )
        .unwrap_err();
        assert!(err.contains("size mismatch"), "{err}");
        assert!(!dest.exists());

        // Wrong checksum rejected.
        let wrong_body_url = serve(b"conn-server-archive-corrupt".to_vec());
        let err = fetch_conn_server_with(
            &root,
            &id,
            &sha256,
            bytes,
            Some(&wrong_body_url),
            &dest,
            orbit_host::download::Transport::HttpOrHttps,
        )
        .unwrap_err();
        assert!(err.contains("checksum mismatch"), "{err}");
        assert!(!dest.exists());

        // Valid download succeeds and publishes dest.
        let good_url = serve(body.to_vec());
        assert_eq!(
            fetch_conn_server_with(
                &root,
                &id,
                &sha256,
                bytes,
                Some(&good_url),
                &dest,
                orbit_host::download::Transport::HttpOrHttps,
            ),
            Ok(true)
        );
        assert_eq!(fs::read(&dest).unwrap(), body);

        // Cached hit skips download even with url=None.
        assert_eq!(
            fetch_conn_server(&root, &id, &sha256, bytes, None, &dest),
            Ok(false)
        );

        // A symlinked cache file pointing to a valid payload must NOT count as a cache hit.
        let outside = dir.path().join("outside-conn-server.tar.gz");
        fs::rename(&dest, &outside).unwrap();
        std::os::unix::fs::symlink(&outside, &dest).unwrap();
        let err = fetch_conn_server(&root, &id, &sha256, bytes, None, &dest).unwrap_err();
        assert!(err.contains("no download URL"), "{err}");
        fs::remove_file(&dest).unwrap();

        // Installed release skips download even when cache is gone and url=None.
        let installed = root.join("conn-server").join(&id);
        for (rel, exec) in [
            ("conn-server", true),
            ("chrome.json", false),
            ("sdk-host/index.mjs", false),
            ("sdk-host/drivers/claude.mjs", false),
            (
                "sdk-host/node_modules/@anthropic-ai/claude-agent-sdk/package.json",
                false,
            ),
        ] {
            let p = installed.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(&p, b"ok").unwrap();
            if exec {
                fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        assert_eq!(
            fetch_conn_server(&root, &id, &sha256, bytes, None, &dest),
            Ok(false)
        );
    }
}
