//! Invocation-guarded lifecycle of one systemd unit in a local Incus guest.

use std::time::Duration;

use serde_json::{json, Value};

use crate::at::At;
use crate::unit_once::{Call, Unit, INTERVAL};
use crate::{bounded, Attempt, Failure, System};

pub(crate) fn invocation_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        && id.bytes().any(|byte| byte != b'0')
}

pub(crate) fn restart(
    unit: &Unit<'_, impl System>,
    at: &At,
    expected: &str,
    expected_members: Option<&[u32]>,
    attempt: Attempt<'_>,
    note: &dyn Fn(&Value) -> Result<(), String>,
) -> Result<String, Failure> {
    let query = |argv: &[String]| {
        let left =
            Duration::from_millis(u64::try_from(unit.left().as_millis()).unwrap_or(u64::MAX));
        if left.is_zero() {
            return Err("restart budget ended".to_owned());
        }
        At::query_local(unit.system, left, argv)
    };
    let changed = || {
        Failure::new(
            "unit.guest_changed",
            "the local guest could not be verified",
        )
    };
    let guest = at.guest_with(unit.system, query).map_err(|_| changed())?;
    let still = || at.still_with(&guest, query).map_err(|_| changed());
    let boot = crate::boot_read(unit.system, &json!({})).map_err(|_| changed())?;
    let identity = guest.identity().map_err(|_| changed())?;
    let record = json!({"unit": unit.name, "invocation_id": expected, "boot_id": boot.boot_id, "init": identity});
    let recovering = match attempt {
        Attempt::Fresh => false,
        Attempt::Recovered(Some(held)) if held == &record => true,
        Attempt::Recovered(_) => {
            return Err(Failure::new(
                "unit.restart_unresolved",
                "no matching restart note",
            ))
        }
    };
    let failed = "unit.restart_failed";
    let timeout = "unit.restart_timeout";
    let read = || {
        still()?;
        let result = unit
            .loaded(failed, timeout)
            .map_err(|error| Failure::new(error.code, "the guest unit could not be read"))?;
        still()?;
        Ok::<_, Failure>(result)
    };
    if !recovering {
        let require_expected = || {
            let shown = read()?;
            if shown.active != "active" || shown.invocation != expected {
                return Err(Failure::new(
                    "unit.invocation_changed",
                    "the expected active invocation is no longer present",
                ));
            }
            Ok(())
        };
        require_expected()?;
        note(&record).map_err(|_| Failure::new(failed, "the restart note could not be saved"))?;
        require_expected()?;
        if let Some(members) = expected_members {
            check_members(unit, at, members)?;
            require_expected()?;
        }
        unit.systemctl(&["try-restart", "--no-block"])
            .map_err(|call| match call {
                Call::Late => Failure::new(timeout, "the guest restart call exceeded its budget"),
                Call::Failed(_) => Failure::new(failed, "the guest restart call failed"),
            })?;
    }
    loop {
        let shown = read()?;
        if shown.invocation != expected && invocation_id(&shown.invocation) {
            match shown.active.as_str() {
                "active" => {
                    return Ok(json!({
                        "state": if recovering { "recovered" } else { "restarted" },
                        "invocation_id": shown.invocation,
                        "active_enter_timestamp_monotonic": shown.entered_us,
                    })
                    .to_string());
                }
                "failed" => return Err(Failure::new(failed, "the new invocation failed")),
                _ => {}
            }
        }
        let left = unit.left();
        if left.is_zero() {
            return Err(Failure::new(timeout, "no new active invocation appeared"));
        }
        unit.system.sleep(INTERVAL.min(left));
    }
}

/// Read a guest's unit invocation and the process facts needed by a caller's policy.
pub(crate) fn processes(unit: &Unit<'_, impl System>, at: &At) -> Result<String, Failure> {
    let query = |argv: &[String]| At::query_local(unit.system, unit.left(), argv);
    let unreadable = || {
        Failure::new(
            "unit.members_unreadable",
            "the unit processes could not be verified",
        )
    };
    let guest = at
        .guest_with(unit.system, query)
        .map_err(|_| unreadable())?;
    let read = || {
        unit.loaded("unit.members_unreadable", "unit.members_unreadable")
            .map_err(|_| unreadable())
    };
    let before = read()?;
    let main_pid = u32::try_from(before.main_pid).map_err(|_| unreadable())?;
    if before.active != "active" || !invocation_id(&before.invocation) || before.main_pid == 0 {
        return Err(unreadable());
    }
    let (descendants, members) = cgroup_members(unit, at)?;
    if descendants != 0 || !members.contains(&main_pid) || members.len() > 256 {
        return Err(unreadable());
    }
    let pids = members
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let output = guest_command(
        unit,
        at,
        &[
            "/usr/bin/ps",
            "ww",
            "-o",
            "pid=,ppid=,sid=,tty=,comm=",
            "-p",
            &pids,
        ],
    )?;
    let facts = process_rows(&output, &members).ok_or_else(unreadable)?;
    if cgroup_members(unit, at)? != (descendants, members) {
        return Err(unreadable());
    }
    let after = read()?;
    at.still_with(&guest, query).map_err(|_| unreadable())?;
    if before.invocation != after.invocation
        || before.main_pid != after.main_pid
        || after.active != "active"
    {
        return Err(unreadable());
    }
    Ok(json!({"invocation_id": before.invocation, "main_pid": before.main_pid, "processes": facts}).to_string())
}

fn process_rows(output: &str, members: &[u32]) -> Option<Vec<Value>> {
    let mut rows = std::collections::BTreeMap::new();
    for line in output.lines() {
        let line = line.trim();
        let (pid, rest) = line.split_once(char::is_whitespace)?;
        let pid = pid.parse::<u32>().ok()?;
        let mut tokens = rest.trim_start().split_whitespace();
        let ppid = tokens.next()?;
        let sid = tokens.next()?;
        let tty = tokens.next()?;
        let comm = rest
            .trim_start()
            .strip_prefix(ppid)?
            .trim_start()
            .strip_prefix(sid)?
            .trim_start()
            .strip_prefix(tty)?
            .trim_start();
        if comm.is_empty()
            || rows
                .insert(
                    pid,
                    json!({"pid": pid, "ppid": ppid.parse::<u32>().ok()?,
            "sid": sid.parse::<u32>().ok()?, "tty": tty, "comm": comm}),
                )
                .is_some()
        {
            return None;
        }
    }
    rows.keys()
        .copied()
        .eq(members.iter().copied())
        .then(|| rows.into_values().collect())
}

/// Re-read one unit's exact guest PID membership before allowing the invocation
/// change. The caller decides which observed members can be interrupted.
fn check_members(unit: &Unit<'_, impl System>, at: &At, expected: &[u32]) -> Result<(), Failure> {
    let (descendants, observed) = cgroup_members(unit, at)?;
    if descendants == 0 && observed == expected {
        return Ok(());
    }
    Err(Failure::new(
        "unit.members_changed",
        "the unit cgroup membership changed",
    ))
}

fn cgroup_members(unit: &Unit<'_, impl System>, at: &At) -> Result<(u32, Vec<u32>), Failure> {
    let unreadable = || {
        Failure::new(
            "unit.members_unreadable",
            "the unit cgroup could not be verified",
        )
    };
    let group = unit
        .systemctl(&["show", "--property=ControlGroup", "--value"])
        .map_err(|_| unreadable())?;
    let group = group.trim();
    if group == "/" || !bounded(group) {
        return Err(unreadable());
    }
    let root = format!("/sys/fs/cgroup{group}");
    let output = guest_command(
        unit,
        at,
        &[
            "/usr/bin/cat",
            "--",
            &format!("{root}/cgroup.stat"),
            &format!("{root}/cgroup.procs"),
        ],
    )?;
    parse_cgroup(&output).ok_or_else(unreadable)
}

fn guest_command(
    unit: &Unit<'_, impl System>,
    at: &At,
    command: &[&str],
) -> Result<String, Failure> {
    let unreadable = || {
        Failure::new(
            "unit.members_unreadable",
            "the unit processes could not be verified",
        )
    };
    let seconds = u32::try_from(unit.left().as_secs().min(5)).unwrap_or(0);
    if seconds == 0 {
        return Err(unreadable());
    }
    let argv = at.exec_local(
        Duration::from_secs(u64::from(seconds)),
        &crate::strings(command),
    );
    let response = unit
        .system
        .exec_bounded(seconds, &argv, 32 * 1024)
        .map_err(|_| unreadable())?;
    if response.code != Some(0) || unit.left().is_zero() {
        return Err(unreadable());
    }
    String::from_utf8(response.stdout).map_err(|_| unreadable())
}

fn parse_cgroup(output: &str) -> Option<(u32, Vec<u32>)> {
    let mut descendants = None;
    let mut members = std::collections::BTreeSet::new();
    for line in output.lines() {
        if let Some(count) = line.strip_prefix("nr_descendants ") {
            descendants = Some(count.parse::<u32>().ok()?);
        } else if !line.starts_with("nr_") {
            members.insert(line.parse::<u32>().ok().filter(|pid| *pid > 0)?);
        }
    }
    Some((descendants?, members.into_iter().collect()))
}

#[cfg(test)]
mod tests {
    use super::{parse_cgroup, process_rows};

    fn cgroup_members_match(output: &str, expected: &[u32]) -> Option<bool> {
        let (descendants, members) = parse_cgroup(output)?;
        Some(descendants == 0 && members == expected)
    }

    #[test]
    fn process_facts_cover_exact_members_and_preserve_command_names() {
        let output = " 5   4  5 pts/0 a command\n 4   1  4 ? server\n";
        let facts = process_rows(output, &[4, 5]).unwrap();
        assert_eq!(facts[0]["pid"], 4);
        assert_eq!(facts[1]["comm"], "a command");
        assert_eq!(facts[1]["tty"], "pts/0");
        assert!(process_rows(output, &[4]).is_none());
        assert!(process_rows(output, &[4, 5, 6]).is_none());
        assert!(process_rows(&format!("{output}{output}"), &[4, 5]).is_none());
    }

    #[test]
    fn guarded_members_must_match_exactly_and_have_no_child_groups() {
        let cgroup = "nr_descendants 0\nnr_dying_descendants 0\n5\n4\n";
        assert_eq!(cgroup_members_match(cgroup, &[4, 5]), Some(true));
        assert_eq!(cgroup_members_match(cgroup, &[4]), Some(false));
        assert_eq!(
            cgroup_members_match(&cgroup.replacen("0", "1", 1), &[4, 5]),
            Some(false)
        );
        assert_eq!(
            cgroup_members_match("nr_dying_descendants 0\n4\n", &[4]),
            None
        );
    }
}
