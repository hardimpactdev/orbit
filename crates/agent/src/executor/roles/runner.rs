//! Carries out [`Step`]s on the node, as root, and reports each step and whether it changed
//! anything. The first failing step stops the run; its error names the step.

use std::collections::HashSet;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::{Owned, Step};

pub const FETCH: &str = include_str!("../../../../../node/scripts/fetch.sh");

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
fn describe(step: &Step) -> String {
    match step {
        Step::Packages(p) => format!("packages {}", p.join(" ")),
        Step::User { name, .. } => format!("user {name}"),
        Step::Dir(o) => format!("dir {}", o.path),
        Step::File { owned, .. } => format!("file {}", owned.path),
        Step::SecretFile { owned, .. } => format!("secret file {}", owned.path),
        Step::Link { path, target } => format!("link {path} -> {target}"),
        Step::Script { name, .. } => format!("script {name}"),
        Step::Service { unit, .. } => format!("service {unit}"),
        Step::WaitHttp { url, .. } => format!("wait for {url}"),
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
}

impl Run {
    fn step(&mut self, step: &Step) -> Result<bool, String> {
        match step {
            Step::Packages(names) => self.packages(names),
            Step::User { name, home } => user(name, home),
            Step::Dir(o) => {
                let created = !Path::new(&o.path).is_dir();
                if created {
                    fs::create_dir_all(&o.path).map_err(|e| e.to_string())?;
                }
                Ok(set_owner(o)? || created)
            }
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
                    return set_owner(owned);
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
            Step::Script {
                body, args, user, ..
            } => script(body, args, user.as_deref()),
            Step::Service {
                unit,
                restart_when,
                reload,
            } => self.service(unit, restart_when, *reload),
            Step::WaitHttp { url, secs } => wait_http(url, *secs).map(|()| false),
            Step::RemoveUnit { unit } => self.remove_unit(unit),
            Step::Remove { path } => remove(path),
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
        let missing: Vec<&str> = names
            .iter()
            .filter(|entry| !entry.split('|').any(installed))
            .map(|entry| entry.split('|').next().unwrap_or(entry))
            .collect();
        if missing.is_empty() {
            return Ok(false);
        }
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
            command(&["systemctl", "daemon-reload"])?;
            self.units_dirty = false;
        }
        let mut changed = false;
        if !succeeds(&["systemctl", "is-enabled", "--quiet", unit]) {
            command(&["systemctl", "enable", "--quiet", unit])?;
            changed = true;
        }
        if !succeeds(&["systemctl", "is-active", "--quiet", unit]) {
            command(&["systemctl", "start", unit])?;
            return Ok(true);
        }
        if restart_when.iter().any(|p| self.changed.contains(p)) {
            let verb = if reload { "reload" } else { "restart" };
            command(&["systemctl", verb, unit])?;
            changed = true;
        }
        Ok(changed)
    }

    fn remove_unit(&mut self, unit: &str) -> Result<bool, String> {
        let path = format!("/etc/systemd/system/{unit}");
        if !Path::new(&path).exists() {
            return Ok(false);
        }
        command(&["systemctl", "disable", "--now", "--quiet", unit])?;
        fs::remove_file(&path).map_err(|e| e.to_string())?;
        command(&["systemctl", "daemon-reload"])?;
        Ok(true)
    }
}

fn installed(package: &str) -> bool {
    Command::new("dpkg-query")
        .args(["-W", "-f=${db:Status-Status}", package])
        .output()
        .is_ok_and(|o| o.status.success() && is_installed_state(&o.stdout))
}

/// dpkg's package state alone: a package the node holds (`hold ok installed`) is installed too,
/// and apt would refuse to touch it.
fn is_installed_state(state: &[u8]) -> bool {
    state == b"installed"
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

fn uid(name: &str) -> Result<u32, String> {
    let c = std::ffi::CString::new(name).map_err(|e| e.to_string())?;
    // SAFETY: c is a valid NUL-terminated string; getpwnam returns null or a pointer to static data we read at once.
    let pw = unsafe { libc::getpwnam(c.as_ptr()) };
    if pw.is_null() {
        return Err(format!("no user {name}"));
    }
    // SAFETY: pw is non-null and points to a valid passwd record.
    Ok(unsafe { (*pw).pw_uid })
}

fn gid(name: &str) -> Result<u32, String> {
    let c = std::ffi::CString::new(name).map_err(|e| e.to_string())?;
    // SAFETY: as in uid, for getgrnam.
    let gr = unsafe { libc::getgrnam(c.as_ptr()) };
    if gr.is_null() {
        return Err(format!("no group {name}"));
    }
    // SAFETY: gr is non-null and points to a valid group record.
    Ok(unsafe { (*gr).gr_gid })
}

/// Sets owner, group and mode. Returns whether any of them changed.
fn set_owner(o: &Owned) -> Result<bool, String> {
    let meta = fs::symlink_metadata(&o.path).map_err(|e| e.to_string())?;
    let (uid, gid) = (uid(&o.owner)?, gid(&o.group)?);
    let mut changed = false;
    if meta.uid() != uid || meta.gid() != gid {
        std::os::unix::fs::chown(&o.path, Some(uid), Some(gid)).map_err(|e| e.to_string())?;
        changed = true;
    }
    if meta.mode() & 0o7777 != o.mode {
        fs::set_permissions(&o.path, fs::Permissions::from_mode(o.mode))
            .map_err(|e| e.to_string())?;
        changed = true;
    }
    Ok(changed)
}

/// Writes `content` when it differs, through a temporary file that `check` must accept.
fn write_file(o: &Owned, content: &[u8], check: Option<&[String]>) -> Result<bool, String> {
    if fs::read(&o.path).is_ok_and(|old| old == content) {
        return set_owner(o);
    }
    let tmp = format!("{}.new", o.path);
    {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|e| e.to_string())?;
        f.write_all(content).map_err(|e| e.to_string())?;
    }
    let staged = Owned {
        path: tmp.clone(),
        ..o.clone()
    };
    set_owner(&staged)?;
    if let Some(check) = check {
        let argv: Vec<String> = check.iter().map(|a| a.replace("{}", &tmp)).collect();
        let argv: Vec<&str> = argv.iter().map(String::as_str).collect();
        if let Err(err) = command(&argv) {
            let _ = fs::remove_file(&tmp);
            return Err(format!("check failed: {err}"));
        }
    }
    fs::rename(&tmp, &o.path).map_err(|e| e.to_string())?;
    Ok(true)
}

fn link(path: &str, target: &str) -> Result<bool, String> {
    if fs::read_link(path).is_ok_and(|t| t == Path::new(target)) {
        return Ok(false);
    }
    let tmp = format!("{path}.new");
    let _ = fs::remove_file(&tmp);
    std::os::unix::fs::symlink(target, &tmp).map_err(|e| e.to_string())?;
    fs::rename(&tmp, path).map_err(|e| e.to_string())?;
    Ok(true)
}

fn remove(path: &str) -> Result<bool, String> {
    match fs::symlink_metadata(path) {
        Err(_) => Ok(false),
        Ok(meta) if meta.is_dir() => fs::remove_dir_all(path).map(|()| true),
        Ok(_) => fs::remove_file(path).map(|()| true),
    }
    .map_err(|e| e.to_string())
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
    fn a_held_package_counts_as_installed() {
        assert!(is_installed_state(b"installed"));
        assert!(!is_installed_state(b"half-installed"));
        assert!(!is_installed_state(b"config-files"));
        assert!(!is_installed_state(b"not-installed"));
        // A package that is installed, held or not, with dpkg-query's own answer for its state.
        let out = Command::new("dpkg-query")
            .args(["-W", "-f=${db:Status-Status}", "dpkg"])
            .output()
            .unwrap();
        assert!(is_installed_state(&out.stdout), "{out:?}");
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
    fn link_and_remove_are_idempotent() {
        let dir = std::env::temp_dir().join(format!("orbit-roles-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("current");
        let path = path.to_str().unwrap();
        assert_eq!(link(path, "v1"), Ok(true));
        assert_eq!(link(path, "v1"), Ok(false));
        assert_eq!(link(path, "v2"), Ok(true));
        assert_eq!(fs::read_link(path).unwrap(), Path::new("v2"));
        assert_eq!(remove(dir.to_str().unwrap()), Ok(true));
        assert_eq!(remove(dir.to_str().unwrap()), Ok(false));
    }

    #[test]
    fn secrets_are_fresh_hex() {
        let (a, b) = (secret().unwrap(), secret().unwrap());
        assert_eq!(a.len(), 32);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }
}
