//! Host-level Node Schedules (`target_type: "node"`) and tick-boundary-safe timer handoff for in-place adoption.
//!
//! Implements [`Guest`] directly on the local node filesystem and systemd (without `incus exec`), and provides
//! [`adopt_handoff`] and [`adopt_rollback`] so an old systemd timer can be replaced by an Omega Schedule (and restored
//! on rollback) without missing a tick or firing twice across a minute boundary.

use std::fs;
use std::io;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};

use super::guest::{Guest, Meta};
use super::spec::{self, Desired, ExecutionContext, Intent};
use super::{ScheduleError, Target, failed, invalid};
use crate::executor::Context;

/// Default host `PATH` for Node Schedules.
pub const HOST_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
const SHELL: &str = "/bin/bash";
const SECS: u64 = 60;

/// If an active timer's next elapse is within this window (2.5 seconds), wait just past the tick before swapping so
/// the old timer cleanly owns that tick and the new timer owns the next tick.
const GUARD_WINDOW_US: i64 = 2_500_000;
/// Margin past the tick (250 ms) after waiting for an imminent tick to elapse.
const POST_TICK_MARGIN_US: i64 = 250_000;
/// Never sleep longer than 3 seconds for a single tick-boundary guard.
const MAX_WAIT_MS: u64 = 3_000;

/// The local host as a [`Guest`] for Node Schedules.
pub struct Host;

impl Host {
    fn run(argv: &[&str]) -> io::Result<(Option<i32>, Vec<u8>)> {
        let out = Command::new("timeout")
            .args(["--kill-after=10", &SECS.to_string()])
            .args(argv)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output()?;
        Ok((out.status.code(), out.stdout))
    }

    fn succeeds(argv: &[&str]) -> bool {
        Self::run(argv).is_ok_and(|(code, _)| code == Some(0))
    }
}

impl Guest for Host {
    fn meta(&mut self, path: &str) -> io::Result<Option<Meta>> {
        match fs::symlink_metadata(path) {
            Ok(m) => Ok(Some(Meta {
                regular: m.file_type().is_file(),
                directory: m.file_type().is_dir(),
                uid: m.uid(),
                gid: m.gid(),
                mode: m.mode() & 0o7777,
            })),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn read(&mut self, path: &str) -> io::Result<String> {
        fs::read_to_string(path)
    }

    fn write(
        &mut self,
        path: &str,
        content: &str,
        uid: u32,
        gid: u32,
        mode: u32,
    ) -> io::Result<()> {
        let dest = Path::new(path);
        let parent = dest
            .parent()
            .ok_or_else(|| io::Error::other("path has no parent"))?;
        let name = dest
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| io::Error::other("path has no file name"))?;
        let tmp = parent.join(format!(".{name}.tmp.{}", std::process::id()));
        fs::write(&tmp, content)?;
        fs::set_permissions(&tmp, fs::Permissions::from_mode(mode))?;
        std::os::unix::fs::chown(&tmp, Some(uid), Some(gid))?;
        fs::rename(&tmp, dest)?;
        Ok(())
    }

    fn rename(&mut self, from: &str, to: &str) -> io::Result<()> {
        fs::rename(from, to)
    }

    fn remove(&mut self, path: &str) -> io::Result<()> {
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }

    fn make_dirs(&mut self, path: &str) -> io::Result<()> {
        fs::create_dir_all(path)
    }

    fn make_dir(&mut self, path: &str) -> io::Result<()> {
        match fs::create_dir(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
            Err(e) => Err(e),
        }
    }

    fn chmod(&mut self, path: &str, mode: u32) -> io::Result<()> {
        fs::set_permissions(path, fs::Permissions::from_mode(mode))
    }

    fn list(&mut self, path: &str) -> io::Result<Vec<String>> {
        let entries = match fs::read_dir(path) {
            Ok(e) => e,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(e),
        };
        let mut names = Vec::new();
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str() {
                names.push(name.to_owned());
            }
        }
        names.sort();
        Ok(names)
    }

    fn group_id(&mut self, name: &str) -> Option<u32> {
        let (code, stdout) = Self::run(&["getent", "group", "--", name]).ok()?;
        if code != Some(0) {
            return None;
        }
        String::from_utf8_lossy(&stdout)
            .trim()
            .split(':')
            .nth(2)?
            .parse()
            .ok()
    }

    fn runnable(&mut self, user: &str, directory: &str) -> bool {
        Self::succeeds(&[
            "su",
            "-s",
            "/bin/sh",
            user,
            "-c",
            "cd -- \"$1\"",
            "--",
            directory,
        ])
    }

    fn systemctl(&mut self, arguments: &[&str]) -> bool {
        let mut argv = vec!["systemctl"];
        argv.extend_from_slice(arguments);
        Self::succeeds(&argv)
    }

    fn unit_state(&mut self, query: &str, unit: &str) -> String {
        Self::run(&["systemctl", query, "--", unit])
            .ok()
            .map(|(_, out)| String::from_utf8_lossy(&out).trim().to_owned())
            .unwrap_or_default()
    }

    fn analyze(&mut self, arguments: &[&str]) -> bool {
        let mut argv = vec!["systemd-analyze"];
        argv.extend_from_slice(arguments);
        Self::succeeds(&argv)
    }

    fn journal(&mut self, unit: &str, lines: usize, max_bytes: usize) -> io::Result<Vec<u8>> {
        let lines_arg = lines.to_string();
        let (code, mut stdout) = Self::run(&[
            "journalctl",
            "-u",
            unit,
            "-n",
            &lines_arg,
            "--reverse",
            "--no-pager",
            "-o",
            "short-iso",
        ])?;
        if code != Some(0) {
            return Err(io::Error::other("journalctl failed"));
        }
        if stdout.len() > max_bytes {
            stdout.truncate(max_bytes);
        }
        Ok(stdout)
    }
}

/// Resolves `(group_name, home)` for a Linux account on the host.
pub fn account_info(user: &str) -> Result<(String, String), ScheduleError> {
    let (code, stdout) =
        Host::run(&["getent", "passwd", "--", user]).map_err(|_| failed("account"))?;
    if code != Some(0) {
        return Err(invalid(format!("no user {user} on the node")));
    }
    let text = String::from_utf8_lossy(&stdout);
    let fields: Vec<&str> = text.trim().split(':').collect();
    if fields.len() < 6 {
        return Err(failed("account"));
    }
    let gid = fields[3];
    let home = fields[5].to_owned();
    let (gcode, gstdout) =
        Host::run(&["getent", "group", "--", gid]).map_err(|_| failed("account"))?;
    let group = if gcode == Some(0) {
        String::from_utf8_lossy(&gstdout)
            .trim()
            .split(':')
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or(user)
            .to_owned()
    } else {
        user.to_owned()
    };
    Ok((group, home))
}

/// Builds a host [`Target`] for Node Schedules.
pub fn target(ctx: &Context) -> Target<Host> {
    Target {
        guest: Host,
        prefix: ctx.roles.prefix.clone(),
        uid: 0,
        gid: 0,
    }
}

/// Inputs for a host Node Schedule intent.
pub struct HostSchedule<'a> {
    pub schedule_id: &'a str,
    pub working_directory: &'a str,
    pub user: Option<&'a str>,
    pub calendar: &'a str,
    pub command: &'a str,
    pub timeout_seconds: u32,
    pub desired: Desired,
}

/// Builds an [`Intent`] for a host Node Schedule.
pub fn intent(ctx: &Context, spec: &HostSchedule<'_>) -> Result<Intent, ScheduleError> {
    let run_user = spec.user.unwrap_or_else(|| ctx.roles.user());
    let (group, home) = account_info(run_user)?;
    Ok(Intent {
        id: spec.schedule_id.to_owned(),
        context: ExecutionContext {
            user: run_user.to_owned(),
            group,
            home,
            working_directory: spec.working_directory.to_owned(),
            shell: SHELL.into(),
            login_shell: true,
        },
        path: HOST_PATH.into(),
        desired: spec.desired,
        calendar: spec.calendar.to_owned(),
        command: spec.command.to_owned(),
        timeout_seconds: spec.timeout_seconds,
    })
}

/// Reads `NextElapseUSecRealtime` (in microseconds since epoch) of a timer unit via `systemctl show --timestamp=unix`.
fn next_elapse_us(timer: &str) -> Option<i64> {
    let (code, stdout) = Host::run(&[
        "systemctl",
        "show",
        "--timestamp=unix",
        "--property=ActiveState,NextElapseUSecRealtime",
        "--",
        timer,
    ])
    .ok()?;
    if code != Some(0) {
        return None;
    }
    parse_next_elapse_us(&String::from_utf8_lossy(&stdout))
}

/// Parses `ActiveState` and `NextElapseUSecRealtime` from `systemctl show --timestamp=unix`.
///
/// With `--timestamp=unix`, systemd formats `NextElapseUSecRealtime` as `@<seconds>` (or empty / `n/a` when unset).
/// Also accepts raw microsecond integers for tests.
pub fn parse_next_elapse_us(show: &str) -> Option<i64> {
    let mut active = false;
    let mut raw: Option<&str> = None;
    for line in show.lines() {
        if let Some(v) = line.strip_prefix("ActiveState=") {
            active = v.trim() == "active";
        } else if let Some(v) = line.strip_prefix("NextElapseUSecRealtime=") {
            raw = Some(v.trim());
        }
    }
    if !active {
        return None;
    }
    let val = raw?;
    if let Some(secs) = val.strip_prefix('@') {
        secs.parse::<i64>().ok().map(|s| s * 1_000_000)
    } else if let Ok(us) = val.parse::<i64>()
        && us > 0
    {
        Some(us)
    } else {
        None
    }
}

/// How long to wait before swapping away from an active timer whose next elapse is `next_us` at wall time `now_us`.
///
/// Returns `Some(duration)` when the timer is about to fire within [`GUARD_WINDOW_US`] so the outgoing timer cleanly
/// owns the imminent tick; returns `None` when safely away from the tick boundary.
pub fn handoff_wait(now_us: i64, next_us: i64) -> Option<Duration> {
    let delta = next_us - now_us;
    if (0..=GUARD_WINDOW_US).contains(&delta) {
        let wait_us = (delta + POST_TICK_MARGIN_US).max(0) as u64;
        let wait_ms = (wait_us / 1_000).min(MAX_WAIT_MS);
        Some(Duration::from_millis(wait_ms))
    } else {
        None
    }
}

fn now_us() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as i64)
        .unwrap_or(0)
}

/// Waits past an imminent tick boundary for `timer`, if it is active and due within [`GUARD_WINDOW_US`].
fn guard_tick_boundary(timer: &str) {
    if let Some(next) = next_elapse_us(timer)
        && let Some(wait) = handoff_wait(now_us(), next)
    {
        tracing::info!(
            timer,
            wait_ms = wait.as_millis() as u64,
            "waiting past imminent timer tick before handoff"
        );
        thread::sleep(wait);
    }
}

/// One Schedule to adopt on the host while disabling its replaced old timer in the same step.
pub struct AdoptSchedule<'a> {
    pub schedule_id: &'a str,
    pub working_directory: &'a str,
    pub user: Option<&'a str>,
    pub calendar: &'a str,
    pub command: &'a str,
    pub timeout_seconds: u32,
    pub desired: Desired,
    pub replace_timer: &'a str,
}

/// Installs the Omega Node Schedule (with `AccuracySec=1s`), verifies it, waits past any imminent tick boundary of
/// `replace_timer`, then disables `replace_timer` and enables the Omega timer in one tight step. Idempotent on repeat.
pub fn adopt_handoff(ctx: &Context, req: &AdoptSchedule<'_>) -> Result<Value, String> {
    let mut t = target(ctx);
    let intent = intent(
        ctx,
        &HostSchedule {
            schedule_id: req.schedule_id,
            working_directory: req.working_directory,
            user: req.user,
            calendar: req.calendar,
            command: req.command,
            timeout_seconds: req.timeout_seconds,
            desired: req.desired,
        },
    )
    .map_err(|e| e.to_string())?;
    let paths = t.paths(req.schedule_id).map_err(|e| e.to_string())?;
    let mut artifacts = spec::render(&intent, &paths).map_err(|e| e.to_string())?;
    // Ensure tight 1-second timer accuracy so minute-level schedules fire reliably at the tick without 1-min coalescing.
    artifacts.timer = artifacts
        .timer
        .replace("Persistent=true\n", "Persistent=true\nAccuracySec=1s\n");

    let old_enabled_before = t.guest.unit_state("is-enabled", req.replace_timer);
    let old_active_before = t.guest.unit_state("is-active", req.replace_timer);
    let new_enabled_before = t.guest.unit_state("is-enabled", &paths.timer_unit);
    let new_active_before = t.guest.unit_state("is-active", &paths.timer_unit);

    let want_enabled = req.desired == Desired::Enabled;
    let files_match = t.guest.read(&paths.script).ok().as_deref()
        == Some(artifacts.script.as_str())
        && t.guest.read(&paths.service).ok().as_deref() == Some(artifacts.service.as_str())
        && t.guest.read(&paths.timer).ok().as_deref() == Some(artifacts.timer.as_str());
    let old_off = old_enabled_before != "enabled" && old_active_before != "active";
    let new_matches = if want_enabled {
        new_enabled_before == "enabled" && new_active_before == "active"
    } else {
        new_enabled_before != "enabled" && new_active_before != "active"
    };

    if files_match && old_off && new_matches {
        return Ok(json!({
            "schedule_id": req.schedule_id,
            "service": paths.service_unit,
            "timer": paths.timer_unit,
            "replace_timer": req.replace_timer,
            "old_timer_state": format!("{old_enabled_before}/{old_active_before}"),
            "new_timer_state": format!("{new_enabled_before}/{new_active_before}"),
            "changed": false,
        }));
    }

    // 1. Validate calendar, runnable account/directory, and stage & write the new Omega Schedule files (timer stays stopped).
    if !t.guest.analyze(&["calendar", &intent.calendar]) {
        return Err(ScheduleError::CalendarInvalid {}.to_string());
    }
    if !t
        .guest
        .runnable(&intent.context.user, &intent.context.working_directory)
    {
        return Err(ScheduleError::TargetUnavailable {}.to_string());
    }
    let gid = t
        .guest
        .group_id(&intent.context.group)
        .ok_or_else(|| failed("schedule-group").to_string())?;
    let etc = format!("/etc/{}", ctx.roles.prefix);
    let scripts_dir = format!("{etc}/schedules");
    let candidates_dir = format!("{etc}/schedule-candidates");
    t.guest
        .make_dirs(&scripts_dir)
        .map_err(|_| failed("prepare-dirs").to_string())?;
    t.guest
        .chmod(&etc, 0o711)
        .map_err(|_| failed("prepare-dirs").to_string())?;
    t.guest
        .chmod(&scripts_dir, 0o711)
        .map_err(|_| failed("prepare-dirs").to_string())?;
    t.guest
        .make_dirs(&candidates_dir)
        .map_err(|_| failed("prepare-dirs").to_string())?;
    t.guest
        .chmod(&candidates_dir, 0o700)
        .map_err(|_| failed("prepare-dirs").to_string())?;

    t.guest
        .write(&paths.script, &artifacts.script, 0, gid, 0o750)
        .map_err(|_| failed("write-script").to_string())?;
    let cand_service = format!("{candidates_dir}/{}", paths.service_unit);
    let cand_timer = format!("{candidates_dir}/{}", paths.timer_unit);
    t.guest
        .write(&cand_service, &artifacts.service, 0, 0, 0o644)
        .map_err(|_| failed("stage-service").to_string())?;
    t.guest
        .write(&cand_timer, &artifacts.timer, 0, 0, 0o644)
        .map_err(|_| failed("stage-timer").to_string())?;
    if !t.guest.analyze(&["verify", &cand_service, &cand_timer]) {
        let _ = t.guest.remove(&cand_service);
        let _ = t.guest.remove(&cand_timer);
        return Err(failed("verify").to_string());
    }
    t.guest
        .rename(&cand_service, &paths.service)
        .map_err(|_| failed("install-service").to_string())?;
    t.guest
        .rename(&cand_timer, &paths.timer)
        .map_err(|_| failed("install-timer").to_string())?;
    if !t.guest.systemctl(&["daemon-reload"]) {
        return Err(failed("daemon-reload").to_string());
    }

    // 2. Tick-boundary guard: never swap right on top of a firing tick.
    guard_tick_boundary(req.replace_timer);

    // 3. Atomic handoff: disable old timer, then enable new timer.
    let old_was_active = t.guest.unit_state("is-active", req.replace_timer) == "active"
        || t.guest.unit_state("is-enabled", req.replace_timer) == "enabled";
    if old_was_active && !t.guest.systemctl(&["disable", "--now", req.replace_timer]) {
        return Err(format!(
            "schedule.handoff_failed: could not disable replaced timer {}",
            req.replace_timer
        ));
    }
    let activate_ok = if want_enabled {
        t.guest.systemctl(&["enable", "--now", &paths.timer_unit])
    } else {
        t.guest.systemctl(&["disable", "--now", &paths.timer_unit])
    };
    if !activate_ok {
        // Restore old timer immediately so no tick is lost.
        if old_was_active {
            let _ = t.guest.systemctl(&["enable", "--now", req.replace_timer]);
        }
        return Err(format!(
            "schedule.handoff_failed: could not activate Omega timer {}",
            paths.timer_unit
        ));
    }

    let old_enabled = t.guest.unit_state("is-enabled", req.replace_timer);
    let old_active = t.guest.unit_state("is-active", req.replace_timer);
    let new_enabled = t.guest.unit_state("is-enabled", &paths.timer_unit);
    let new_active = t.guest.unit_state("is-active", &paths.timer_unit);

    Ok(json!({
        "schedule_id": req.schedule_id,
        "service": paths.service_unit,
        "timer": paths.timer_unit,
        "replace_timer": req.replace_timer,
        "old_timer_state": format!("{old_enabled}/{old_active}"),
        "new_timer_state": format!("{new_enabled}/{new_active}"),
        "changed": true,
    }))
}

/// Rolls back an adopted Omega Schedule: guards the tick boundary, disables the Omega timer, re-enables the replaced
/// old timer, and deletes the Omega Schedule's unit and script files.
pub fn adopt_rollback(
    ctx: &Context,
    schedule_id: &str,
    replace_timer: &str,
    enable_old: bool,
) -> Result<Value, String> {
    let mut t = target(ctx);
    let paths = t.paths(schedule_id).map_err(|e| e.to_string())?;
    guard_tick_boundary(&paths.timer_unit);
    let _ = t.guest.systemctl(&["disable", "--now", &paths.timer_unit]);
    if enable_old && !t.guest.systemctl(&["enable", "--now", replace_timer]) {
        return Err(format!(
            "schedule.rollback_failed: could not re-enable replaced timer {replace_timer}"
        ));
    }
    for path in [&paths.timer, &paths.service, &paths.script, &paths.run] {
        let _ = t.guest.remove(path);
    }
    let _ = t.guest.systemctl(&["daemon-reload"]);
    let _ = t.guest.systemctl(&["reset-failed", &paths.service_unit]);
    let _ = t.guest.systemctl(&["reset-failed", &paths.timer_unit]);
    let old_enabled = t.guest.unit_state("is-enabled", replace_timer);
    let old_active = t.guest.unit_state("is-active", replace_timer);
    Ok(json!({
        "schedule_id": schedule_id,
        "replace_timer": replace_timer,
        "old_timer_state": format!("{old_enabled}/{old_active}"),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_systemd_unix_timestamp_and_computes_handoff_wait() {
        let show = "ActiveState=active\nNextElapseUSecRealtime=@1765000060\n";
        assert_eq!(parse_next_elapse_us(show), Some(1_765_000_060_000_000));
        assert_eq!(
            parse_next_elapse_us("ActiveState=inactive\nNextElapseUSecRealtime=@1765000060\n"),
            None
        );
        assert_eq!(
            parse_next_elapse_us("ActiveState=active\nNextElapseUSecRealtime=n/a\n"),
            None
        );

        let next = 1_765_000_060_000_000;
        // 30s away: safe, no wait needed.
        assert_eq!(handoff_wait(next - 30_000_000, next), None);
        // 1s away: wait ~1.25s to clear the tick cleanly.
        assert_eq!(
            handoff_wait(next - 1_000_000, next),
            Some(Duration::from_millis(1_250))
        );
        // Past tick: no wait.
        assert_eq!(handoff_wait(next + 500_000, next), None);
    }
}
