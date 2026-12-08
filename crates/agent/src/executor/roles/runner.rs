//! Carries out [`Step`]s on the node, as root, and reports each step and whether it changed
//! anything. The first failing step stops the run; its error names the step.
//!
//! Files, folders, links and removals go through `orbit-host`'s `file_ensure`, and units through
//! its `manager_ensure` and `unit_ensure`; packages, users, scripts and the HTTP wait stay
//! commands here.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::{Owned, Step};

/// Runs `steps` in order in a run of their own. Returns one `{"step", "changed"}` entry per step.
pub fn run(steps: &[Step]) -> Result<Vec<Value>, String> {
    Run::default().steps(steps)
}

/// A short, secret-free description of a step.
pub(super) fn describe(step: &Step) -> String {
    match step {
        Step::OsRelease { .. } => "os release check".into(),
        Step::Packages(p) => format!("packages {}", p.join(" ")),
        Step::User { name, .. } => format!("user {name}"),
        Step::Dir(o) => format!("dir {}", o.path),
        Step::File { owned, .. } => format!("file {}", owned.path),
        Step::SecretFile { owned, .. } => format!("secret file {}", owned.path),
        Step::DropIn { owned, .. } => format!("drop-in {}", owned.path),
        Step::Sysctl { owned, key, value } => format!("sysctl {key} = {value} in {}", owned.path),
        Step::DatabaseServersRunning { prefix, .. } => {
            format!("database server containers under {prefix} running")
        }
        Step::Link { path, target } => format!("link {path} -> {target}"),
        Step::Fetch { dest, .. } => format!("fetch {dest}"),
        Step::IncusInstall { .. } => "incus install".into(),
        Step::InstanceHostFree(r) => format!("instance host {} free", r.project),
        Step::InstanceHostRemove(r) => format!("remove instance host {}", r.project),
        Step::Script { name, .. } => format!("script {name}"),
        Step::Service { unit, .. } => format!("service {unit}"),
        Step::InstanceHost(h) => format!("instance host {}", h.project),
        Step::InstanceImage(i) => format!("instance image {}/{}", i.project, i.image),
        Step::DatabaseRemove { prefix, .. } => format!("remove database servers under {prefix}"),
        Step::WaitHttp { url, .. } => format!("wait for {url}"),
        Step::Release {
            package, version, ..
        } => format!("release tool {package} {version}"),
        Step::ReverbRelease(r) => format!("reverb release {} at {}", r.install, r.reference),
        Step::MailpitBind(b) => format!("mailpit settings {}", b.file.path),
        Step::Caddy(c) => c.describe(),
        Step::BridgeFirewall(f) => match f.state {
            super::instances::BridgeFirewallState::Present { port } => {
                format!("bridge firewall allow {}-{} tcp/{port}", f.bridge, f.tag)
            }
            super::instances::BridgeFirewallState::Absent => {
                format!("bridge firewall remove {}-{}", f.bridge, f.tag)
            }
        },
        Step::RemoveUnit { unit } => format!("remove unit {unit}"),
        Step::Remove { path } => format!("remove {path}"),
        Step::RemoveUser { name } => format!("remove user {name}"),
    }
}

/// One run of steps, which can span several roles: `node.converge` runs all its roles in one
/// run, so a path one role changes (a runtime's `current` link) restarts the services of a later
/// role that depend on it.
#[derive(Default)]
pub struct Run {
    /// Paths that changed in this run; services restart or reload on them.
    changed: HashSet<String>,
    /// A unit file changed and systemd has not reloaded since.
    units_dirty: bool,
    apt_updated: bool,
    /// dpkg's installed packages, read once per run and again after an install.
    packages: Option<BTreeSet<String>>,
    /// `node.converge` with `full`: steps that compare live state with a digest re-apply anyway.
    full: bool,
    /// The address the Gateway records for each development container on the node, by container name, when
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

/// `file_ensure` on the node, with `content` held for it. Answers whether it changed anything.
fn ensure(order: Value, content: Option<&[u8]>) -> Result<bool, String> {
    let mut system = orbit_host::NodeSystem::new();
    let mut order = order;
    if let Some(content) = content {
        order["content"] = system.blob(content.to_vec());
    }
    orbit_host::file_ensure(&system, &order)
        .map(|changes| changes > 0)
        .map_err(host_error)
}

fn owner(o: &Owned) -> Value {
    json!({"user": o.owner, "group": o.group, "mode": format!("{:04o}", o.mode)})
}

impl Run {
    /// A run for `node.converge`; `full` re-applies live state a digest says is in place.
    pub fn new(full: bool) -> Self {
        Self {
            full,
            ..Self::default()
        }
    }

    /// Carries the Gateway's recorded development container addresses, by container name, to the instance-host step.
    pub fn with_dev_addresses(mut self, addresses: BTreeMap<String, String>) -> Self {
        self.dev_addresses = Some(addresses);
        self
    }

    /// The problems steps met since the last call, which did not fail them.
    pub fn take_problems(&mut self) -> Vec<String> {
        std::mem::take(&mut self.problems)
    }

    /// Runs `steps` in order. Returns one `{"step", "changed"}` entry per step.
    pub fn steps(&mut self, steps: &[Step]) -> Result<Vec<Value>, String> {
        let mut report = Vec::with_capacity(steps.len());
        for step in steps {
            let what = describe(step);
            let changed = self.step(step).map_err(|err| format!("{what}: {err}"))?;
            tracing::info!(step = %what, changed, "role step");
            report.push(json!({"step": what, "changed": changed}));
        }
        Ok(report)
    }

    fn step(&mut self, step: &Step) -> Result<bool, String> {
        match step {
            Step::OsRelease { releases } => {
                check_os_release(Path::new("/etc/os-release"), releases)?;
                Ok(false)
            }
            Step::Packages(names) => self.packages(names),
            Step::User { name, home } => user(name, home),
            Step::Dir(o) => ensure(
                json!({"state": "directory", "path": o.path, "owner": owner(o)}),
                None,
            ),
            Step::File {
                owned,
                content,
                check,
            } => {
                let changed = write_file(owned, content.as_bytes(), check.as_deref())?;
                self.mark(&owned.path, changed);
                Ok(changed)
            }
            Step::SecretFile { owned, template } => {
                if Path::new(&owned.path).exists() {
                    // The secret stays: the same bytes again converge only the owner and mode.
                    let held = fs::read(&owned.path).map_err(|e| e.to_string())?;
                    return write_file(owned, &held, None);
                }
                let content = template.replace("{{secret}}", &secret()?);
                write_file(owned, content.as_bytes(), None)?;
                self.mark(&owned.path, true);
                Ok(true)
            }
            Step::DropIn { owned, content } => {
                // The unit's drop-in folder, which other drop-ins may share.
                if let Some(folder) = Path::new(&owned.path).parent().and_then(Path::to_str) {
                    let folder = Owned::root(folder, 0o755);
                    ensure(
                        json!({"state": "directory", "path": folder.path, "owner": owner(&folder)}),
                        None,
                    )?;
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
                match super::database::read_active(active)? {
                    Some(active) => {
                        super::database::start_stopped(&super::database::Docker, prefix, &active)
                    }
                    // No converge or server create named the active servers yet: none is known to be live.
                    None => Ok(false),
                }
            }
            Step::Link { path, target } => {
                let changed = link(path, target)?;
                self.mark(path, changed);
                Ok(changed)
            }
            Step::Fetch { url, sha256, dest } => {
                let changed = fetch(url, sha256, Path::new(dest), orbit_host::egress_proxy())?;
                self.mark(dest, changed);
                Ok(changed)
            }
            Step::IncusInstall {
                base,
                client,
                nested_conf,
            } => {
                let changed = super::instances::incus_install(base, client, nested_conf)?;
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
                super::instances::host_remove(&orbit_incus::Local::default(), r, "ufw")
            }
            Step::Script {
                body, args, user, ..
            } => {
                let changed = script(body, args, user.as_deref())?;
                // A script that changed something wrote the paths it names, such as Caddy's binary.
                for path in args.iter().filter(|a| a.starts_with('/')) {
                    self.mark(path, changed);
                }
                Ok(changed)
            }
            Step::Service {
                unit,
                restart_when,
                reload_when,
            } => self.service(unit, restart_when, reload_when),
            Step::InstanceHost(host) => {
                let (changed, problems) =
                    super::instances::converge(host, self.full, self.dev_addresses.as_ref())?;
                self.problems.extend(problems);
                Ok(changed)
            }
            Step::InstanceImage(img) => super::instances::build_image(img),
            Step::DatabaseRemove { prefix, purge } => super::database::remove_all(prefix, *purge),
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
                Ok(changed)
            }
            Step::ReverbRelease(release) => {
                let changed = super::reverb_release::converge(
                    &mut super::reverb_release::Native,
                    release,
                    orbit_host::egress_proxy().as_deref(),
                )?;
                // Reverb's Service step restarts on the link.
                self.mark(&release.install, changed);
                Ok(changed)
            }
            Step::MailpitBind(bind) => {
                let gateway = crate::executor::instance::incus::bridge_address(&bind.bridge)?
                    .ok_or_else(|| format!("bridge {} has no IPv4 address", bind.bridge))?;
                let changed = write_file(
                    &bind.file,
                    super::mailpit::environment(bind, &gateway).as_bytes(),
                    None,
                )?;
                self.mark(&bind.file.path, changed);
                let admitted = super::instances::admit(
                    &bind.bridge,
                    vec![super::mailpit::ufw_rule(bind, &gateway)],
                    "ufw",
                )?;
                Ok(changed || admitted)
            }
            Step::Caddy(super::caddy::Publish::Service {
                unit,
                restart_when,
                reload_when,
                lock,
            }) => self.service_with_lock(unit, restart_when, reload_when, Some(lock)),
            Step::Caddy(action) => {
                let changed = super::caddy::run_publish(action, &self.changed)?;
                if let Some(path) = action.changed_path() {
                    self.mark(path, changed);
                }
                Ok(changed)
            }
            Step::BridgeFirewall(rule) => super::instances::apply_bridge_firewall(rule, "ufw"),
            Step::RemoveUnit { unit } => self.remove_unit(unit),
            Step::Remove { path } => {
                let changed = ensure(
                    json!({"state": "absent", "path": path, "recursive": true}),
                    None,
                )?;
                // A removed drop-in, like a written one, reloads systemd at once and restarts nothing.
                if changed && is_drop_in(path) {
                    manager()?;
                } else {
                    self.mark(path, changed);
                }
                Ok(changed)
            }
            Step::RemoveUser { name } => {
                if !exists_user(name) {
                    return Ok(false);
                }
                command(&["userdel", name])?;
                Ok(true)
            }
        }
    }

    fn mark(&mut self, path: &str, changed: bool) {
        if changed {
            self.changed.insert(path.to_string());
            if path.starts_with("/etc/systemd/system/") {
                self.units_dirty = true;
            }
        }
    }

    fn packages(&mut self, names: &[String]) -> Result<bool, String> {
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
            command_env(
                &argv,
                &[
                    ("DEBIAN_FRONTEND", "noninteractive"),
                    ("NEEDRESTART_MODE", "l"),
                ],
            )
        };
        if !self.apt_updated {
            apt(&["update", "-q"])?;
            self.apt_updated = true;
        }
        let mut args = vec![
            "install",
            "-y",
            "-q",
            "--no-upgrade",
            "--no-install-recommends",
        ];
        args.extend(missing);
        apt(&args)?;
        Ok(true)
    }

    fn service(
        &mut self,
        unit: &str,
        restart_when: &[String],
        reload_when: &[String],
    ) -> Result<bool, String> {
        self.service_with_lock(unit, restart_when, reload_when, None)
    }

    fn service_with_lock(
        &mut self,
        unit: &str,
        restart_when: &[String],
        reload_when: &[String],
        caddy_lock: Option<&str>,
    ) -> Result<bool, String> {
        let held = match caddy_lock {
            Some(path) => {
                let system = orbit_host::NodeSystem::new();
                let (uid, gid) = orbit_host::System::root_ids(&system);
                Some((
                    path,
                    orbit_host::lock_private(&system, path, uid, gid, orbit_host::LOCK_WAIT)
                        .map_err(host_error)?,
                ))
            }
            None => None,
        };
        // Read before the reload below: a reload clears `NeedDaemonReload`, and a unit whose
        // file changed outside this run must still restart.
        let before = super::check::read_unit(unit);
        if self.units_dirty || before.as_ref().is_some_and(|u| u.need_reload) {
            manager()?;
            self.units_dirty = false;
        }
        let started = orbit_host::unit_ensure(
            &orbit_host::NodeSystem::new(),
            &json!({"unit": unit, "enabled": true, "state": "running", "budget_ms": 60_000}),
        )
        .map_err(host_error)?
            > 0;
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
            Some("reload") => {
                if let Some((lock_path, lock)) = &held {
                    orbit_host::caddy_reload_locked(
                        &orbit_host::NodeSystem::new(),
                        unit,
                        lock_path,
                        orbit_host::CaddyReload::Always,
                        lock,
                    )
                    .map_err(host_error)?;
                } else {
                    command(&["systemctl", "reload", unit])?;
                }
                Ok(true)
            }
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

    fn remove_unit(&mut self, unit: &str) -> Result<bool, String> {
        let path = format!("/etc/systemd/system/{unit}");
        if !Path::new(&path).exists() {
            return Ok(false);
        }
        orbit_host::unit_ensure(
            &orbit_host::NodeSystem::new(),
            &json!({"unit": unit, "enabled": false, "state": "stopped", "budget_ms": 60_000}),
        )
        .map_err(host_error)?;
        ensure(json!({"state": "absent", "path": path}), None)?;
        manager()?;
        Ok(true)
    }
}

/// Installs or keeps the pinned release Tool, as `tool.install` does for the `release` manager. Answers its link and
/// whether it changed.
fn release(
    prefix: &str,
    package: &str,
    version: &str,
    artifact: &super::pins::Artifact,
    source: &str,
) -> Result<(String, bool), String> {
    use crate::executor::processes::check::Clock;
    use crate::executor::tools::{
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
        processes: Vec::new(),
        release: Some(release::ReleaseInput {
            url: artifact.url.into(),
            sha256: artifact.sha256.into(),
            source: source.into(),
            unit: None,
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
    let answer = release::write(&apt, Kind::Converge, &input).map_err(|e| e.to_string())?;
    let link = answer["path"].as_str().unwrap_or_default().to_owned();
    Ok((link, answer["outcome"] == "applied"))
}

/// A role's release Tool has no Processes to restart after a write: its unit is a role step.
struct NoProcesses(crate::executor::processes::check::Clock);

impl crate::executor::tools::Checks for NoProcesses {
    fn targets(
        &self,
        processes: &[crate::executor::processes::check::Dependent],
    ) -> Result<
        Vec<Box<dyn crate::executor::processes::check::Checked + '_>>,
        crate::executor::tools::ToolError,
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
    orbit_host::manager_ensure(
        &orbit_host::NodeSystem::new(),
        &json!({"reloaded": true, "budget_ms": 60_000}),
    )
    .map(drop)
    .map_err(host_error)
}

fn exists_user(name: &str) -> bool {
    crate::executor::accounts::uid(name).is_ok()
}

fn user(name: &str, home: &str) -> Result<bool, String> {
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

/// Writes `content` with its owner and mode when any of them differs. `check` runs first on a staged copy beside the
/// file (`{}` is its path), with the same owner and mode, and a failed check leaves the file as it was.
pub(super) fn write_file(
    o: &Owned,
    content: &[u8],
    check: Option<&[String]>,
) -> Result<bool, String> {
    if let Some(check) = check {
        let staged = format!("{}.new", o.path);
        ensure(
            json!({"state": "file", "path": staged, "owner": owner(o)}),
            Some(content),
        )?;
        let argv: Vec<String> = check.iter().map(|a| a.replace("{}", &staged)).collect();
        let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
        let checked = command(&argv);
        ensure(json!({"state": "absent", "path": staged}), None)?;
        checked.map_err(|err| format!("check failed: {err}"))?;
    }
    ensure(
        json!({"state": "file", "path": o.path, "owner": owner(o)}),
        Some(content),
    )
}

fn link(path: &str, target: &str) -> Result<bool, String> {
    ensure(
        json!({"state": "link", "path": path, "target": target, "user": "root", "group": "root"}),
        None,
    )
}

/// 16 random bytes as 32 hex characters.
fn secret() -> Result<String, String> {
    let mut buf = [0u8; 16];
    fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut buf))
        .map_err(|e| format!("read /dev/urandom: {e}"))?;
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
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

pub(super) fn run_script(body: &str, args: &[String], user: Option<&str>) -> Result<bool, String> {
    script(body, args, user)
}

/// How long one pinned download may take.
const FETCH_SECS: u32 = 900;

/// Keeps `dest` when it already holds `sha256`, else downloads `url` beside it through `proxy` and renames it into place
/// once its SHA-256 matches. The URL and the proxy reach curl in its configuration on standard input, never in its
/// arguments, and curl runs with a cleared environment. Answers whether `dest` changed.
fn fetch(url: &str, sha256: &str, dest: &Path, proxy: Option<String>) -> Result<bool, String> {
    if crate::executor::agent_install::runtime::sha256_file(dest).is_ok_and(|found| found == sha256)
    {
        return Ok(false);
    }
    let folder = dest
        .parent()
        .ok_or_else(|| format!("{} has no folder", dest.display()))?;
    fs::create_dir_all(folder).map_err(|e| format!("create {}: {e}", folder.display()))?;
    let part = std::path::PathBuf::from(format!("{}.part", dest.display()));
    let config = format!(
        "url = \"{url}\"\noutput = \"{}\"\nfail\nsilent\nshow-error\nlocation\nretry = 3\nproto = \"=https\"\nproto-redir = \"=https\"\n{}",
        part.display(),
        orbit_host::curl_proxy(proxy.as_deref())
    );
    use orbit_host::System as _;
    let exit = orbit_host::NodeSystem::new()
        .exec(
            FETCH_SECS,
            &orbit_host::strings(&["/usr/bin/curl", "-q", "--config", "-"]),
            Some(config.as_bytes()),
        )
        .map_err(|e| format!("curl: {e}"))?;
    if !exit.success() {
        let _ = fs::remove_file(&part);
        return Err(format!(
            "download of {url} failed (curl exit {:?}): {}",
            exit.code,
            orbit_redact::redact_tail(&exit.stderr(), 5)
        ));
    }
    let found = crate::executor::agent_install::runtime::sha256_file(&part)
        .map_err(|e| format!("read {}: {e}", part.display()))?;
    if found != sha256 {
        let _ = fs::remove_file(&part);
        return Err(format!("checksum mismatch for {url}"));
    }
    fs::rename(&part, dest).map_err(|e| format!("rename {}: {e}", dest.display()))?;
    Ok(true)
}

fn script(body: &str, args: &[String], user: Option<&str>) -> Result<bool, String> {
    let mut argv: Vec<&str> = Vec::new();
    if let Some(user) = user {
        argv.extend(["runuser", "-u", user, "--"]);
    }
    argv.extend(["sh", "-c", body, "sh"]);
    argv.extend(args.iter().map(String::as_str));
    let out = command(&argv)?;
    match out
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .map(str::trim)
    {
        Some("changed") => Ok(true),
        Some("unchanged") => Ok(false),
        other => Err(format!(
            "script printed {other:?}, not changed or unchanged"
        )),
    }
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

fn succeeds(argv: &[&str]) -> bool {
    Command::new(argv[0])
        .args(&argv[1..])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

pub(super) fn command(argv: &[&str]) -> Result<String, String> {
    command_env(argv, &[])
}

/// Runs a command and returns its stdout. On failure the error carries the program name and
/// the tail of its stderr; arguments stay out of it.
pub(super) fn command_env(argv: &[&str], env: &[(&str, &str)]) -> Result<String, String> {
    let out = Command::new(argv[0])
        .args(&argv[1..])
        .envs(env.iter().copied())
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("{}: {e}", argv[0]))?;
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
    }
    let tail = orbit_redact::redact_tail(&String::from_utf8_lossy(&out.stderr), 5);
    Err(format!("{} exited with {}: {tail}", argv[0], out.status))
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let digest = crate::executor::agent_install::runtime::sha256_file(&dest).unwrap();
        // The URL is never read: the file already holds the pin.
        assert_eq!(
            fetch("https://invalid.invalid/a.deb", &digest, &dest, None),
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
        let err = fetch(&url, &"0".repeat(64), &dest, None).unwrap_err();
        assert!(err.starts_with("download of "), "{err}");
        assert!(!dest.exists());
        assert!(!dir.path().join("cache/a.deb.part").exists());
    }

    #[test]
    fn script_reports_its_last_line() {
        assert_eq!(script("echo hi; echo changed", &[], None), Ok(true));
        assert_eq!(
            script("echo \"$1\"", &["unchanged".into()], None),
            Ok(false)
        );
        assert!(script("echo maybe", &[], None).is_err());
        let err = script("echo oops >&2; exit 3", &[], None).unwrap_err();
        assert!(err.contains("oops"), "{err}");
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
        let err = script(body, &[], None).unwrap_err();
        assert!(!err.contains("KEY_LINE_"), "{err}");
        assert!(!err.contains("ghp_"), "{err}");
        assert!(err.contains("[REDACTED]"), "{err}");
        assert!(err.contains("denied"), "{err}");
    }

    fn me() -> (String, String) {
        let id = |flag: &str| {
            let out = Command::new("id").arg(flag).output().expect("id runs");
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
        assert!(err.contains("check failed"), "{err}");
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
        let current = "/opt/orbit-runtime/current";
        let reverb = [
            "/etc/systemd/system/orbit-websocket.service".to_string(),
            current.to_string(),
        ];
        // One role's step changed `current` (a script that names it, standing in for app-dev's link flip).
        let flip = |out: &str| Step::Script {
            name: "flip",
            body: if out == "changed" {
                "echo changed"
            } else {
                "echo unchanged"
            },
            args: vec![current.into()],
            user: None,
        };
        let mut run = Run::default();
        run.steps(&[flip("changed")]).unwrap();
        // The later role's own step finds it in place, yet its service still restarts in the same run.
        run.steps(&[flip("unchanged")]).unwrap();
        assert_eq!(run.action(&reverb, &[], || false), Some("restart"));
        // A run of its own (a separate role action) would not know.
        let mut alone = Run::default();
        alone.steps(&[flip("unchanged")]).unwrap();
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
    fn secrets_are_fresh_hex() {
        let (a, b) = (secret().unwrap(), secret().unwrap());
        assert_eq!(a.len(), 32);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }
}
