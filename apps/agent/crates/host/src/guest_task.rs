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

/// Re-read one unit's exact guest PID membership before allowing the invocation
/// change. The caller decides which observed members can be interrupted.
fn check_members(unit: &Unit<'_, impl System>, at: &At, expected: &[u32]) -> Result<(), Failure> {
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
    let left = unit.left();
    let seconds = u32::try_from(left.as_secs().min(5)).unwrap_or(0);
    if seconds == 0 {
        return Err(unreadable());
    }
    let command = vec![
        "/usr/bin/cat".to_owned(),
        "--".to_owned(),
        format!("{root}/cgroup.stat"),
        format!("{root}/cgroup.procs"),
    ];
    let argv = at.exec_local(Duration::from_secs(u64::from(seconds)), &command);
    let response = unit
        .system
        .exec_bounded(seconds, &argv, 32 * 1024)
        .map_err(|_| unreadable())?;
    let output = std::str::from_utf8(&response.stdout).map_err(|_| unreadable())?;
    if response.code != Some(0) || unit.left().is_zero() {
        return Err(unreadable());
    }
    if cgroup_members_match(output, expected).ok_or_else(unreadable)? {
        return Ok(());
    }
    Err(Failure::new(
        "unit.members_changed",
        "the unit cgroup membership changed",
    ))
}

fn cgroup_members_match(output: &str, expected: &[u32]) -> Option<bool> {
    let mut descendants = None;
    let mut members = std::collections::BTreeSet::new();
    for line in output.lines() {
        if let Some(count) = line.strip_prefix("nr_descendants ") {
            descendants = Some(count.parse::<u32>().ok()?);
        } else if !line.starts_with("nr_") {
            members.insert(line.parse::<u32>().ok().filter(|pid| *pid > 0)?);
        }
    }
    Some(descendants? == 0 && members.into_iter().eq(expected.iter().copied()))
}

#[cfg(test)]
mod tests {
    use super::cgroup_members_match;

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
