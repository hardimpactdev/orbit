//! Carries out [`Step`]s on the node, as root, and reports each step and whether it changed
//! anything. The first failing step stops the run; its error names the step.
//!
//! Files, folders, links and removals go through `orbit-host`'s `file_ensure`, and units through
//! its `manager_ensure` and `unit_ensure`; packages, users, scripts and the HTTP wait stay
//! commands here.

use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use orbit_host::System;
use serde_json::{Value, json};

use super::{Owned, Step};

pub const FETCH: &str = include_str!("../../../../../node/scripts/fetch.sh");

/// Orbit's refusal when a path or package a role wants is held by something Orbit did not make.
pub const PREREQUISITE_CONFLICT: &str = "role.prerequisite_conflict";

/// apt waits this long for dpkg locks, matching Orbit's `role.install-prerequisites`.
const DPKG_LOCK: &str = "DPkg::Lock::Timeout=300";

/// The `role.*` error code at the start of `error`, such as `role.prerequisite_conflict`.
pub fn error_code(error: &str) -> Option<&str> {
    let (code, _) = error.split_once(": ")?;
    code.starts_with("role.").then_some(code)
}

fn conflict(detail: impl std::fmt::Display) -> String {
    format!("{PREREQUISITE_CONFLICT}: {detail}")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PathKind {
    Directory,
    File,
    Link,
}

fn resolve_owner_native(user: &str, group: &str) -> Option<(u32, u32)> {
    let system = orbit_host::NodeSystem::new();
    Some((system.user(user).ok()?, system.group(group).ok()?))
}

/// Refuses an existing path whose type or owner is not what Orbit expects, before any write.
fn check_path(
    path: &str,
    expected: PathKind,
    owner_user: &str,
    owner_group: &str,
    resolve_owner: &dyn Fn(&str, &str) -> Option<(u32, u32)>,
) -> Result<(), String> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotADirectory => {
            return Err(conflict(format!("{path}: an ancestor is not a directory")));
        }
        Err(e) => return Err(format!("stat {path}: {e}")),
    };
    let ft = meta.file_type();
    let kind_ok = match expected {
        PathKind::Directory => ft.is_dir(),
        PathKind::File => ft.is_file(),
        PathKind::Link => ft.is_symlink(),
    };
    if !kind_ok {
        let want = match expected {
            PathKind::Directory => "directory",
            PathKind::File => "regular file",
            PathKind::Link => "symlink",
        };
        return Err(conflict(format!("{path} is not a {want}")));
    }
    let Some((uid, gid)) = resolve_owner(owner_user, owner_group) else {
        return Err(conflict(format!(
            "{path} already exists before {owner_user}:{owner_group} was created"
        )));
    };
    if meta.uid() != uid || meta.gid() != gid {
        return Err(conflict(format!(
            "{path} is owned by {}:{}, not {owner_user}:{owner_group} ({uid}:{gid})",
            meta.uid(),
            meta.gid()
        )));
    }
    Ok(())
}

/// Refuses a release Tool link that exists and is not a symlink into Orbit's Tool folder.
fn check_release_link(prefix: &str, package: &str, source: &str) -> Result<(), String> {
    let layout = crate::executor::tools::release::layout(Path::new("/"), prefix, package, source);
    let meta = match fs::symlink_metadata(&layout.link) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotADirectory => {
            return Err(conflict(format!(
                "{}: an ancestor is not a directory",
                layout.link.display()
            )));
        }
        Err(e) => return Err(format!("stat {}: {e}", layout.link.display())),
    };
    if !meta.file_type().is_symlink() {
        return Err(conflict(format!(
            "{} is not a link Orbit made",
            layout.link.display()
        )));
    }
    let target = fs::read_link(&layout.link)
        .map_err(|e| format!("read link {}: {e}", layout.link.display()))?;
    if !target.starts_with(&layout.root) {
        return Err(conflict(format!(
            "{} points outside {}",
            layout.link.display(),
            layout.root.display()
        )));
    }
    Ok(())
}

fn check_step_paths(
    step: &Step,
    resolve_owner: &dyn Fn(&str, &str) -> Option<(u32, u32)>,
) -> Result<(), String> {
    match step {
        Step::Dir(o) => check_path(
            &o.path,
            PathKind::Directory,
            &o.owner,
            &o.group,
            resolve_owner,
        ),
        Step::File { owned: o, .. } | Step::SecretFile { owned: o, .. } => {
            check_path(&o.path, PathKind::File, &o.owner, &o.group, resolve_owner)
        }
        Step::MailpitBind(b) => check_path(
            &b.file.path,
            PathKind::File,
            &b.file.owner,
            &b.file.group,
            resolve_owner,
        ),
        Step::Link { path, .. } => check_path(path, PathKind::Link, "root", "root", resolve_owner),
        Step::Release {
            prefix,
            package,
            source,
            ..
        } => check_release_link(prefix, package, source),
        _ => Ok(()),
    }
}

/// Checks every path a role's steps write before any step mutates the host.
fn preflight(
    steps: &[Step],
    resolve_owner: &dyn Fn(&str, &str) -> Option<(u32, u32)>,
) -> Result<(), String> {
    for step in steps {
        check_step_paths(step, resolve_owner)?;
    }
    Ok(())
}

/// Runs `steps` in order after checking every managed path for ownership or type conflicts.
/// Returns one `{"step", "changed"}` entry per step.
pub fn run(steps: &[Step]) -> Result<Vec<Value>, String> {
    preflight(steps, &resolve_owner_native)?;
    let mut run = Run::default();
    let mut report = Vec::with_capacity(steps.len());
    for step in steps {
        let what = describe(step);
        let changed = run.step(step).map_err(|err| {
            if error_code(&err).is_some() {
                err
            } else {
                format!("{what}: {err}")
            }
        })?;
        tracing::info!(step = %what, changed, "role step");
        report.push(json!({"step": what, "changed": changed}));
    }
    Ok(report)
}

/// A short, secret-free description of a step.
pub(super) fn describe(step: &Step) -> String {
    match step {
        Step::Packages(p) => format!("packages {}", p.join(" ")),
        Step::User { name, .. } => format!("user {name}"),
        Step::Dir(o) => format!("dir {}", o.path),
        Step::File { owned, .. } => format!("file {}", owned.path),
        Step::SecretFile { owned, .. } => format!("secret file {}", owned.path),
        Step::Link { path, target } => format!("link {path} -> {target}"),
        Step::Script { name, .. } => format!("script {name}"),
        Step::Service { unit, .. } => format!("service {unit}"),
        Step::InstanceHost(h) => format!("instance host {}", h.project),
        Step::PostgresRemove { server, .. } => {
            format!("remove postgres server {}", server.container)
        }
        Step::WaitHttp { url, .. } => format!("wait for {url}"),
        Step::Release {
            package, version, ..
        } => format!("release tool {package} {version}"),
        Step::MailpitBind(b) => format!("mailpit settings {}", b.file.path),
        Step::RemoveUnit { unit } => format!("remove unit {unit}"),
        Step::Remove { path } => format!("remove {path}"),
        Step::RemoveUser { name } => format!("remove user {name}"),
    }
}

#[derive(Default)]
struct Run {
    /// Paths that changed in this run; services restart on them.
    changed: HashSet<String>,
    /// A unit file changed and systemd has not reloaded since.
    units_dirty: bool,
    apt_updated: bool,
    /// dpkg's installed packages, read once per run and again after an install.
    packages: Option<BTreeSet<String>>,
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
    fn step(&mut self, step: &Step) -> Result<bool, String> {
        match step {
            Step::Packages(names) => self.packages(names),
            Step::User { name, home } => user(name, home),
            Step::Dir(o) => {
                check_path(
                    &o.path,
                    PathKind::Directory,
                    &o.owner,
                    &o.group,
                    &resolve_owner_native,
                )?;
                ensure(
                    json!({"state": "directory", "path": o.path, "owner": owner(o)}),
                    None,
                )
            }
            Step::File {
                owned,
                content,
                check,
            } => {
                check_path(
                    &owned.path,
                    PathKind::File,
                    &owned.owner,
                    &owned.group,
                    &resolve_owner_native,
                )?;
                let changed = write_file(owned, content.as_bytes(), check.as_deref())?;
                self.mark(&owned.path, changed);
                Ok(changed)
            }
            Step::SecretFile { owned, template } => {
                check_path(
                    &owned.path,
                    PathKind::File,
                    &owned.owner,
                    &owned.group,
                    &resolve_owner_native,
                )?;
                if fs::symlink_metadata(&owned.path).is_ok() {
                    // The secret stays: the same bytes again converge only the owner and mode.
                    let held = fs::read(&owned.path).map_err(|e| e.to_string())?;
                    return write_file(owned, &held, None);
                }
                let content = template.replace("{{secret}}", &secret()?);
                write_file(owned, content.as_bytes(), None)?;
                self.mark(&owned.path, true);
                Ok(true)
            }
            Step::Link { path, target } => {
                check_path(path, PathKind::Link, "root", "root", &resolve_owner_native)?;
                let changed = link(path, target)?;
                self.mark(path, changed);
                Ok(changed)
            }
            Step::Script {
                body, args, user, ..
            } => script(body, args, user.as_deref()),
            Step::Service {
                unit,
                restart_when,
                reload,
            } => self.service(unit, restart_when, *reload),
            Step::InstanceHost(host) => super::instances::converge(host),
            Step::PostgresRemove { server, purge } => super::database::remove(server, *purge),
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
            Step::MailpitBind(bind) => {
                check_path(
                    &bind.file.path,
                    PathKind::File,
                    &bind.file.owner,
                    &bind.file.group,
                    &resolve_owner_native,
                )?;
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
            Step::RemoveUnit { unit } => self.remove_unit(unit),
            Step::Remove { path } => ensure(
                json!({"state": "absent", "path": path, "recursive": true}),
                None,
            ),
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
            .get_or_insert_with(|| crate::observer::packages::installed().into_keys().collect())
            .clone();
        let changed = packages_with(&installed, &mut self.apt_updated, names, command_output)?;
        if changed {
            self.packages = None;
        }
        Ok(changed)
    }

    fn service(
        &mut self,
        unit: &str,
        restart_when: &[String],
        reload: bool,
    ) -> Result<bool, String> {
        if self.units_dirty {
            manager()?;
            self.units_dirty = false;
        }
        let changed = orbit_host::unit_ensure(
            &orbit_host::NodeSystem::new(),
            &json!({"unit": unit, "enabled": true, "state": "running", "budget_ms": 60_000}),
        )
        .map_err(host_error)?
            > 0;
        // A unit that was already running reads the changed files only after a restart (or a reload).
        if !changed && restart_when.iter().any(|p| self.changed.contains(p)) {
            let verb = if reload { "reload" } else { "restart" };
            command(&["systemctl", verb, unit])?;
            return Ok(true);
        }
        Ok(changed)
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
    let answer = release::write(&apt, Kind::Converge, &input).map_err(|e| {
        if matches!(
            e.code,
            "tool.release_destination_unmanaged" | "tool.package_already_installed"
        ) {
            conflict(e.detail)
        } else {
            e.to_string()
        }
    })?;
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

/// systemd has loaded the unit files on disk (`daemon-reload` once when a unit needs it).
fn manager() -> Result<(), String> {
    orbit_host::manager_ensure(
        &orbit_host::NodeSystem::new(),
        &json!({"reloaded": true, "budget_ms": 60_000}),
    )
    .map(drop)
    .map_err(host_error)
}

fn exists_user(name: &str) -> bool {
    uid(name).is_ok()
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

pub(super) fn uid(name: &str) -> Result<u32, String> {
    let c = std::ffi::CString::new(name).map_err(|e| e.to_string())?;
    // SAFETY: c is a valid NUL-terminated string; getpwnam returns null or a pointer to static data we read at once.
    let pw = unsafe { libc::getpwnam(c.as_ptr()) };
    if pw.is_null() {
        return Err(format!("no user {name}"));
    }
    // SAFETY: pw is non-null and points to a valid passwd record.
    Ok(unsafe { (*pw).pw_uid })
}

/// Writes `content` with its owner and mode when any of them differs. `check` runs first on a staged copy beside the
/// file (`{}` is its path), with the same owner and mode, and a failed check leaves the file as it was.
fn write_file(o: &Owned, content: &[u8], check: Option<&[String]>) -> Result<bool, String> {
    if let Some(check) = check {
        let staged = format!("{}.new", o.path);
        check_path(
            &staged,
            PathKind::File,
            &o.owner,
            &o.group,
            &resolve_owner_native,
        )?;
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

fn command(argv: &[&str]) -> Result<String, String> {
    command_env(argv, &[])
}

/// Runs a command and returns its stdout. On failure the error carries the program name and
/// the tail of its stderr; arguments stay out of it.
fn command_env(argv: &[&str], env: &[(&str, &str)]) -> Result<String, String> {
    let (ok, stdout, stderr) = command_output(argv, env)?;
    if ok {
        return Ok(stdout);
    }
    Err(format!("{} failed: {}", argv[0], last_lines(&stderr, 5)))
}

fn command_output(argv: &[&str], env: &[(&str, &str)]) -> Result<(bool, String, String), String> {
    let out = Command::new(argv[0])
        .args(&argv[1..])
        .envs(env.iter().copied())
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("{}: {e}", argv[0]))?;
    Ok((
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    ))
}

fn last_lines(text: &str, count: usize) -> String {
    let tail: Vec<&str> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .rev()
        .take(count)
        .collect();
    tail.into_iter().rev().collect::<Vec<_>>().join(" | ")
}

fn first_removed_package(stdout: &str) -> Option<&str> {
    stdout
        .lines()
        .find_map(|line| line.strip_prefix("Remv ")?.split_whitespace().next())
        .filter(|name| !name.is_empty())
}

fn is_apt_conflict(output: &str) -> bool {
    output.contains("remove is disabled")
        || output.contains("would be removed")
        || output.contains("Conflicts:")
        || output.contains("Breaks:")
        || output.contains("held broken packages")
}

fn check_apt_simulation(
    missing: &[&str],
    success: bool,
    stdout: &str,
    stderr: &str,
) -> Result<(), String> {
    if let Some(removed) = first_removed_package(stdout) {
        return Err(conflict(format!(
            "installing {} would remove {removed}",
            missing.join(" ")
        )));
    }
    if success {
        return Ok(());
    }
    let combined = format!("{stdout}\n{stderr}");
    let tail = last_lines(&combined, 5);
    if is_apt_conflict(&combined) {
        return Err(conflict(format!(
            "installing {}: {tail}",
            missing.join(" ")
        )));
    }
    Err(format!("apt-get simulate failed: {tail}"))
}

/// Installs missing Debian packages with `--no-remove` after simulating the transaction, refusing
/// any package removal or conflict with [`PREREQUISITE_CONFLICT`].
fn packages_with(
    installed: &BTreeSet<String>,
    apt_updated: &mut bool,
    names: &[String],
    mut run_cmd: impl FnMut(&[&str], &[(&str, &str)]) -> Result<(bool, String, String), String>,
) -> Result<bool, String> {
    let missing: Vec<&str> = names
        .iter()
        .filter(|entry| !entry.split('|').any(|p| installed.contains(p)))
        .map(|entry| entry.split('|').next().unwrap_or(entry))
        .collect();
    if missing.is_empty() {
        return Ok(false);
    }
    let env = [
        ("LC_ALL", "C"),
        ("DEBIAN_FRONTEND", "noninteractive"),
        ("NEEDRESTART_MODE", "l"),
    ];
    if !*apt_updated {
        let (ok, _out, err) = run_cmd(&["apt-get", "-o", DPKG_LOCK, "update", "-q"], &env)?;
        if !ok {
            return Err(format!("apt-get update failed: {}", last_lines(&err, 5)));
        }
        *apt_updated = true;
    }
    let mut simulate = vec![
        "apt-get",
        "-o",
        DPKG_LOCK,
        "install",
        "--simulate",
        "--no-install-recommends",
        "--no-remove",
        "--",
    ];
    simulate.extend_from_slice(&missing);
    let (ok, stdout, stderr) = run_cmd(&simulate, &env)?;
    check_apt_simulation(&missing, ok, &stdout, &stderr)?;

    let mut install = vec![
        "apt-get",
        "-o",
        DPKG_LOCK,
        "install",
        "-y",
        "-q",
        "--no-install-recommends",
        "--no-remove",
        "--",
    ];
    install.extend_from_slice(&missing);
    let (ok, stdout, stderr) = run_cmd(&install, &env)?;
    if !ok {
        let combined = format!("{stdout}\n{stderr}");
        let tail = last_lines(&combined, 5);
        if is_apt_conflict(&combined) {
            return Err(conflict(format!(
                "installing {}: {tail}",
                missing.join(" ")
            )));
        }
        return Err(format!("apt-get install failed: {tail}"));
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn secrets_are_fresh_hex() {
        let (a, b) = (secret().unwrap(), secret().unwrap());
        assert_eq!(a.len(), 32);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }

    #[test]
    fn path_conflict_refuses_before_any_change() {
        let (user, group) = me();
        let base =
            std::env::temp_dir().join(format!("orbit-roles-conflict-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&base).unwrap();
        let first_dir = base.join("created-if-not-preflighted");
        let bad_file = base.join("composer.json");
        // Directory in place of a managed file (Orbit's role_prerequisites conflict test).
        fs::create_dir(&bad_file).unwrap();

        let steps = [
            Step::Dir(Owned::new(
                first_dir.to_str().unwrap(),
                &user,
                &group,
                0o755,
            )),
            Step::File {
                owned: Owned::new(bad_file.to_str().unwrap(), &user, &group, 0o644),
                content: "{\"require\":{}}\n".into(),
                check: None,
            },
        ];
        let err = run(&steps).unwrap_err();
        assert_eq!(error_code(&err), Some(PREREQUISITE_CONFLICT), "{err}");
        assert!(err.contains("composer.json"), "{err}");
        assert!(
            !first_dir.exists(),
            "conflict must refuse before any earlier step changes the host"
        );
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn dir_file_secret_link_and_owner_conflicts_return_prerequisite_conflict() {
        let (user, group) = me();
        let base = std::env::temp_dir().join(format!("orbit-roles-kinds-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&base).unwrap();
        let regular = base.join("plain");
        fs::write(&regular, "data").unwrap();
        let folder = base.join("folder");
        fs::create_dir(&folder).unwrap();
        let symlink = base.join("sym");
        std::os::unix::fs::symlink(&regular, &symlink).unwrap();

        let my_ids = resolve_owner_native(&user, &group).unwrap();
        let same_owner = |_: &str, _: &str| Some(my_ids);
        let other_owner = |_: &str, _: &str| Some((my_ids.0 + 1, my_ids.1 + 1));
        let missing_owner = |_: &str, _: &str| None;

        // Wrong file types.
        for (path, kind) in [
            (&regular, PathKind::Directory),
            (&symlink, PathKind::Directory),
            (&folder, PathKind::File),
            (&symlink, PathKind::File),
            (&regular, PathKind::Link),
            (&folder, PathKind::Link),
        ] {
            let err =
                check_path(path.to_str().unwrap(), kind, &user, &group, &same_owner).unwrap_err();
            assert_eq!(error_code(&err), Some(PREREQUISITE_CONFLICT), "{err}");
        }

        // Right type, wrong owner or owner not yet created.
        for (path, kind) in [
            (&regular, PathKind::File),
            (&folder, PathKind::Directory),
            (&symlink, PathKind::Link),
        ] {
            let err =
                check_path(path.to_str().unwrap(), kind, &user, &group, &other_owner).unwrap_err();
            assert_eq!(error_code(&err), Some(PREREQUISITE_CONFLICT), "{err}");
            let err = check_path(path.to_str().unwrap(), kind, &user, &group, &missing_owner)
                .unwrap_err();
            assert_eq!(error_code(&err), Some(PREREQUISITE_CONFLICT), "{err}");
        }

        // Ancestor that is a regular file.
        let under_file = regular.join("child");
        let err = check_path(
            under_file.to_str().unwrap(),
            PathKind::File,
            &user,
            &group,
            &same_owner,
        )
        .unwrap_err();
        assert_eq!(error_code(&err), Some(PREREQUISITE_CONFLICT), "{err}");

        // SecretFile symlink is refused without following the symlink.
        let secret_steps = [Step::SecretFile {
            owned: Owned::new(symlink.to_str().unwrap(), &user, &group, 0o600),
            template: "KEY={{secret}}\n".into(),
        }];
        let err = run(&secret_steps).unwrap_err();
        assert_eq!(error_code(&err), Some(PREREQUISITE_CONFLICT), "{err}");
        assert_eq!(fs::read_to_string(&regular).unwrap(), "data");

        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn package_install_uses_no_remove_and_refuses_conflicts_before_install() {
        let installed = BTreeSet::from(["curl".to_string()]);
        let mut updated = false;
        let mut calls: Vec<String> = Vec::new();
        let changed = packages_with(
            &installed,
            &mut updated,
            &["curl".into(), "docker.io|docker-ce".into(), "git".into()],
            |argv, _| {
                calls.push(argv.join(" "));
                Ok((true, String::new(), String::new()))
            },
        )
        .unwrap();
        assert!(changed);
        assert_eq!(
            calls,
            [
                "apt-get -o DPkg::Lock::Timeout=300 update -q",
                "apt-get -o DPkg::Lock::Timeout=300 install --simulate --no-install-recommends --no-remove -- docker.io git",
                "apt-get -o DPkg::Lock::Timeout=300 install -y -q --no-install-recommends --no-remove -- docker.io git",
            ]
        );

        // Simulated removal refuses with role.prerequisite_conflict before real apt-get install.
        let mut updated = true;
        let mut calls = Vec::new();
        let err = packages_with(
            &installed,
            &mut updated,
            &["docker.io|docker-ce".into()],
            |argv, _| {
                calls.push(argv.join(" "));
                Ok((
                    true,
                    "Remv containerd.io [1.7.0]\nInst docker.io (24.0)\n".into(),
                    String::new(),
                ))
            },
        )
        .unwrap_err();
        assert_eq!(error_code(&err), Some(PREREQUISITE_CONFLICT), "{err}");
        assert!(err.contains("containerd.io"), "{err}");
        assert_eq!(
            calls.len(),
            1,
            "must not run real apt-get install after conflict"
        );

        // --no-remove failure from apt-get simulation also surfaces role.prerequisite_conflict.
        let mut calls = Vec::new();
        let err = packages_with(
            &installed,
            &mut updated,
            &["docker.io|docker-ce".into()],
            |argv, _| {
                calls.push(argv.join(" "));
                Ok((
                    false,
                    String::new(),
                    "E: Packages need to be removed but remove is disabled.\n".into(),
                ))
            },
        )
        .unwrap_err();
        assert_eq!(error_code(&err), Some(PREREQUISITE_CONFLICT), "{err}");
        assert_eq!(calls.len(), 1);
    }
}
