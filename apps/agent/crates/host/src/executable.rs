//! Fixed version and self-update help inspection under a non-root account.
use serde::{Deserialize, Serialize};

use std::io::Read as _;
use std::os::unix::process::CommandExt as _;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crate::nss::Login;
use crate::{absolute, invalid, parse, Exit, Failure, System, NAME};

/// Each probe's time, then the grace before its process group is killed, as `timeout --kill-after=1 1` gave it.
const PROBE_TIME: Duration = Duration::from_secs(1);
const KILL_AFTER: Duration = Duration::from_secs(1);
const OUTPUT_LIMIT: usize = 16 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    path: String,
    user: String,
    banner: String,
}

/// Sanitized evidence from the two fixed probes.
#[derive(Debug, Serialize)]
pub struct Inspection {
    version: Option<String>,
    exact: bool,
    self_update: bool,
}

/// Run only the two fixed probes. Raw executable output never reaches the receipt.
///
/// # Errors
///
/// Refuses invalid paths, banner labels and privileged or unknown accounts.
pub fn executable_inspect(
    system: &impl System,
    input: &serde_json::Value,
) -> Result<Inspection, Failure> {
    let Input { path, user, banner } = parse(input)?;
    if !absolute(&path)
        || user == "root"
        || !NAME.is_match(&user)
        || banner.is_empty()
        || banner.len() > 32
        || !banner.bytes().all(|byte| byte.is_ascii_alphanumeric())
        || !system.user(&user).is_ok_and(|uid| uid != 0)
    {
        return Err(invalid("executable inspection"));
    }
    let login = crate::nss::login(&user)
        .filter(|login| login.uid != 0 && login.name == user)
        .ok_or_else(|| invalid("executable inspection"))?;
    let probe = |args: &[&str]| {
        run_as(&login, &path, args, PROBE_TIME, OUTPUT_LIMIT).filter(|exit| exit.code == Some(0))
    };
    let version = probe(&["--version"]).and_then(|exit| String::from_utf8(exit.stdout).ok());
    let (version, exact) = version
        .as_deref()
        .map_or((None, false), |output| version_token(output, &banner));
    Ok(Inspection {
        version,
        exact,
        self_update: probe(&["self-update", "--help"]).is_some(),
    })
}

/// Runs `path args` as `login`, as `runuser -u <user> -- setpriv --no-new-privs -- <path> <args>` did: its supplementary
/// groups, primary group and uid (real, effective and saved), no new privileges, and the environment runuser gives an empty
/// one (HOME, USER and LOGNAME, read from util-linux runuser on Ubuntu 24.04; no PATH, no SHELL), with standard input empty and standard error discarded. The child leads its own process
/// group: at `limit` it gets SIGTERM, a second later SIGKILL. `None` when it could not start, outran its time or wrote more
/// than `max` bytes.
fn run_as(login: &Login, path: &str, args: &[&str], limit: Duration, max: usize) -> Option<Exit> {
    let groups: Vec<rustix::process::Gid> = login
        .groups
        .iter()
        .map(|gid| rustix::process::Gid::from_raw(*gid))
        .collect();
    let (uid, gid) = (
        rustix::process::Uid::from_raw(login.uid),
        rustix::process::Gid::from_raw(login.gid),
    );
    let mut command = Command::new(path);
    command
        .args(args)
        .env_clear()
        .env("HOME", &login.home)
        .env("USER", &login.name)
        .env("LOGNAME", &login.name)
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0);
    let drop_privileges = rustix::process::geteuid().is_root();
    // SAFETY: the closure makes only raw system calls (no allocation, no lock) between fork and exec.
    unsafe {
        command.pre_exec(move || {
            if drop_privileges {
                rustix::thread::set_thread_groups(&groups)?;
                rustix::thread::set_thread_gid(gid)?;
                rustix::thread::set_thread_uid(uid)?;
            }
            rustix::thread::set_no_new_privs(true)?;
            Ok(())
        });
    }
    let mut child = command.spawn().ok()?;
    let pipe = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        pipe.take(u64::try_from(max).unwrap_or(u64::MAX).saturating_add(1))
            .read_to_end(&mut bytes)
            .map(|_| bytes)
    });
    let group = rustix::process::Pid::from_raw(i32::try_from(child.id()).ok()?)?;
    let start = Instant::now();
    let mut signalled = None;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {}
            Err(_) => break None,
        }
        let elapsed = start.elapsed();
        if signalled.is_none() && elapsed >= limit {
            let _ = rustix::process::kill_process_group(group, rustix::process::Signal::TERM);
            signalled = Some(elapsed);
        } else if signalled.is_some_and(|at| elapsed >= at + KILL_AFTER) {
            let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    // A descendant that kept the pipe open would block the reader: end the group before reading.
    let _ = rustix::process::kill_process_group(group, rustix::process::Signal::KILL);
    let bytes = reader.join().ok()?.ok()?;
    let status = status?;
    if signalled.is_some() || bytes.len() > max {
        return None;
    }
    Some(Exit {
        code: status.code(),
        stdout: bytes,
        stderr: Vec::new(),
    })
}

fn version_token(output: &str, banner: &str) -> (Option<String>, bool) {
    let output = output.trim();
    let line = output.split('\n').next().unwrap_or_default();
    let version = line
        .strip_prefix(banner)
        .and_then(|rest| rest.strip_prefix(' '))
        .filter(|value| {
            !value.is_empty()
                && value.len() <= 40
                && value
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f' | b'.'))
        });
    (
        version.map(str::to_owned),
        version.is_some() && line == output,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn script(body: &str) -> (tempfile::TempDir, String) {
        use std::os::unix::fs::PermissionsExt as _;
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("tool");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = path.to_str().unwrap().to_owned();
        (folder, path)
    }

    fn me() -> Login {
        crate::nss::login(&std::env::var("USER").unwrap()).unwrap()
    }

    #[test]
    fn run_as_gives_the_runuser_environment_and_no_new_privileges() {
        // /usr/bin/env prints exactly the environment the program got (sh would add its own PATH and PWD).
        let login = me();
        let exit = run_as(&login, "/usr/bin/env", &[], Duration::from_secs(2), 4096).unwrap();
        assert_eq!(exit.code, Some(0));
        let mut lines: Vec<String> = String::from_utf8(exit.stdout)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        lines.sort();
        assert_eq!(
            lines,
            [
                format!("HOME={}", login.home),
                format!("LOGNAME={}", login.name),
                format!("USER={}", login.name)
            ]
        );
        let (_folder, path) = script(
            r"pwd; grep '^NoNewPrivs' /proc/self/status | tr -d ' \t'; read line || echo stdin-empty; echo oops >&2",
        );
        let exit = run_as(&login, &path, &[], Duration::from_secs(2), 4096).unwrap();
        assert_eq!(
            String::from_utf8(exit.stdout).unwrap(),
            "/\nNoNewPrivs:1\nstdin-empty\n"
        );
    }

    #[test]
    fn run_as_bounds_time_output_and_reports_exit_codes() {
        let login = me();
        let (_a, quiet) = script("exit 3");
        assert_eq!(
            run_as(&login, &quiet, &[], Duration::from_secs(2), 64)
                .unwrap()
                .code,
            Some(3)
        );
        let (_b, args) = script(r#"printf '%s,' "$@""#);
        assert_eq!(
            run_as(
                &login,
                &args,
                &["self-update", "--help"],
                Duration::from_secs(2),
                64
            )
            .unwrap()
            .stdout,
            b"self-update,--help,"
        );
        let (_c, loud) = script("head -c 100 /dev/zero");
        assert!(run_as(&login, &loud, &[], Duration::from_secs(2), 99).is_none());
        assert!(run_as(&login, &loud, &[], Duration::from_secs(2), 100).is_some());
        // Ignores SIGTERM and leaves a child holding the pipe: SIGKILL to the group still ends it within the grace.
        let (_d, stuck) = script("trap '' TERM; sleep 30 & sleep 30");
        let start = Instant::now();
        assert!(run_as(&login, &stuck, &[], Duration::from_millis(200), 64).is_none());
        assert!(
            start.elapsed() < Duration::from_secs(3),
            "{:?}",
            start.elapsed()
        );
        assert!(run_as(&login, "/nonexistent/tool", &[], Duration::from_secs(1), 64).is_none());
    }

    #[test]
    fn only_a_bounded_token_reaches_the_receipt() {
        assert_eq!(
            version_token(" Tool 0.9.0\n", "Tool"),
            (Some("0.9.0".into()), true)
        );
        assert_eq!(
            version_token("Tool 0.9.0\nsecret", "Tool"),
            (Some("0.9.0".into()), false)
        );
        assert_eq!(version_token("Tool secret", "Tool"), (None, false));
    }
}
