//! Carries out [`Step`]s on the node, as root, and reports each step and whether it changed
//! anything. The first failing step stops the run; its error names the step.
//!
//! Files, folders, links and removals go through `orbit-host`'s `file_ensure`, and units through
//! its `manager_ensure` and `unit_ensure`; packages, users, scripts and the HTTP wait stay
//! commands here.

use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::{Owned, Step};

/// Runs `steps` in order. Returns one `{"step", "changed"}` entry per step.
pub fn run(steps: &[Step]) -> Result<Vec<Value>, String> {
    let mut run = Run::default();
    let mut report = Vec::with_capacity(steps.len());
    for step in steps {
        let what = describe(step);
        let changed = run.step(step).map_err(|err| format!("{what}: {err}"))?;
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
        Step::Fetch { dest, .. } => format!("fetch {dest}"),
        Step::RuntimeBuild(b) => format!("runtime {}", b.root),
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
            Step::Link { path, target } => {
                let changed = link(path, target)?;
                self.mark(path, changed);
                Ok(changed)
            }
            Step::Fetch { artifact, dest } => {
                let changed = fetch(artifact, dest)?;
                self.mark(dest, changed);
                Ok(changed)
            }
            Step::RuntimeBuild(build) => {
                let changed = super::runtime::converge(build)?;
                self.mark(&format!("{}/current", build.root), changed);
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
        let mut args = vec!["install", "-y", "-q", "--no-install-recommends"];
        args.extend(missing);
        apt(&args)?;
        Ok(true)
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

/// Downloads one pinned HTTPS artifact in-process via `orbit_host::download_ensure`.
fn fetch(artifact: &super::pins::Artifact, dest: &str) -> Result<bool, String> {
    fetch_with(artifact, dest, &orbit_host::NodeSystem::new())
}

fn fetch_with(
    artifact: &super::pins::Artifact,
    dest: &str,
    system: &impl orbit_host::System,
) -> Result<bool, String> {
    use crate::executor::tools::release::{current_owner, redirect_hosts};
    let (user, group) = current_owner()?;
    let path = Path::new(dest);
    if let Some(parent) = path.parent() {
        let mut cursor = PathBuf::new();
        for component in parent.components() {
            cursor.push(component);
            if cursor != Path::new("/") && !cursor.exists() {
                ensure(
                    json!({
                        "state": "directory",
                        "path": cursor.to_string_lossy(),
                        "owner": {"user": user, "group": group, "mode": "0755"}
                    }),
                    None,
                )?;
            }
        }
    }
    let expected = match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => {
            use sha2::{Digest as _, Sha256};
            let mut file = fs::File::open(path).map_err(|e| format!("open {dest}: {e}"))?;
            let mut hasher = Sha256::new();
            std::io::copy(&mut file, &mut hasher).map_err(|e| format!("read {dest}: {e}"))?;
            let digest = format!("{:x}", hasher.finalize());
            if digest == artifact.sha256 {
                json!("absent")
            } else {
                json!({"sha256": digest})
            }
        }
        _ => json!("absent"),
    };
    let order = json!({
        "path": dest,
        "url": artifact.url,
        "redirect_hosts": redirect_hosts(artifact.url),
        "sha256": artifact.sha256,
        "max_bytes": orbit_host::DOWNLOAD_MAX_BYTES,
        "budget_ms": 600_000,
        "expected": expected,
        "owner": {
            "user": user,
            "group": group,
            "mode": "0644"
        }
    });
    let done = orbit_host::download_ensure(system, &order).map_err(host_error)?;
    Ok(done.changes > 0)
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
    let out = Command::new(argv[0])
        .args(&argv[1..])
        .envs(env.iter().copied())
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("{}: {e}", argv[0]))?;
    if out.status.success() {
        return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    let tail: Vec<&str> = stderr.lines().rev().take(5).collect();
    let tail: Vec<&str> = tail.into_iter().rev().collect();
    Err(format!(
        "{} exited with {}: {}",
        argv[0],
        out.status,
        tail.join(" | ")
    ))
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
    fn fetch_downloads_in_process_refuses_bad_redirects_and_digests_and_replays() {
        use sha2::{Digest as _, Sha256};
        use std::io::Write as _;

        struct FakeNet {
            reply: std::cell::RefCell<Result<Option<String>, String>>,
            body: std::cell::RefCell<Vec<u8>>,
            hits: std::cell::RefCell<usize>,
        }
        impl orbit_host::System for FakeNet {
            fn change(&self, _: u32, argv: &[String]) -> Result<String, String> {
                Err(format!("unexpected change {argv:?}"))
            }
            fn run_clean(&self, _: Duration, argv: &[String]) -> Result<String, String> {
                Err(format!("unexpected run_clean {argv:?}"))
            }
            fn fetch_https(
                &self,
                _url: &str,
                _budget: Duration,
                max_bytes: u64,
                dest: &mut fs::File,
            ) -> Result<Option<String>, String> {
                *self.hits.borrow_mut() += 1;
                let next = self.reply.borrow().clone()?;
                if next.is_none() {
                    let data = self.body.borrow();
                    if data.len() as u64 > max_bytes {
                        return Err("oversize".into());
                    }
                    dest.write_all(&data).map_err(|e| e.to_string())?;
                }
                Ok(next)
            }
        }

        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("cache/composer.phar");
        let dest_str = dest.to_str().unwrap();
        let sha: &'static str =
            Box::leak(format!("{:x}", Sha256::digest(b"composer-bytes")).into_boxed_str());

        // Non-HTTPS URL refused before transfer.
        let net = FakeNet {
            reply: std::cell::RefCell::new(Ok(None)),
            body: std::cell::RefCell::new(b"composer-bytes".to_vec()),
            hits: std::cell::RefCell::new(0),
        };
        let http_art = super::super::pins::Artifact {
            url: "http://getcomposer.org/download/2.9.5/composer.phar",
            sha256: sha,
        };
        assert!(fetch_with(&http_art, dest_str, &net).is_err());
        assert_eq!(*net.hits.borrow(), 0);

        // Redirect refused for non-GitHub URLs.
        let art = super::super::pins::Artifact {
            url: "https://getcomposer.org/download/2.9.5/composer.phar",
            sha256: sha,
        };
        *net.reply.borrow_mut() = Ok(Some("https://evil.example.org/composer.phar".into()));
        let err = fetch_with(&art, dest_str, &net).unwrap_err();
        assert!(err.starts_with("file.download_failed:"), "{err}");
        assert!(!dest.exists());

        // Wrong digest refused.
        *net.reply.borrow_mut() = Ok(None);
        *net.body.borrow_mut() = b"tampered".to_vec();
        let err = fetch_with(&art, dest_str, &net).unwrap_err();
        assert!(err.starts_with("file.download_digest_mismatch:"), "{err}");
        assert!(!dest.exists());

        // Valid bytes succeed and repeat is unchanged without hitting network.
        *net.body.borrow_mut() = b"composer-bytes".to_vec();
        assert_eq!(fetch_with(&art, dest_str, &net), Ok(true));
        let hits = *net.hits.borrow();
        assert_eq!(fetch_with(&art, dest_str, &net), Ok(false));
        assert_eq!(*net.hits.borrow(), hits);

        // Corrupted cached file is atomically replaced.
        fs::write(&dest, b"corrupt").unwrap();
        assert_eq!(fetch_with(&art, dest_str, &net), Ok(true));
        assert_eq!(fs::read(&dest).unwrap(), b"composer-bytes");
    }
}
