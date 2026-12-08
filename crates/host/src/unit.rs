//! `systemd.unit.ensure`: one unit, enabled or disabled, running or stopped. The unit name comes from input.
//! [`manager_ensure`] (`systemd.manager.ensure`) converges the one systemd manager on the machine: it reloads once when a
//! unit still needs that, and it never starts a service.

use std::sync::LazyLock;

use std::time::Duration;

use regex::Regex;
use serde::Deserialize;

use crate::{invalid, parse, strings, Changes, Failure, System};

const SYSTEMCTL: &str = "/usr/bin/systemctl";

static UNIT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[A-Za-z0-9@_.:-]{1,200}\.(service|timer|socket)$").expect("a valid pattern")
});

/// A systemd unit's desired enablement and activity.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(test, derive(Deserialize), serde(deny_unknown_fields))]
pub struct UnitEnsure {
    /// Unit name with its service, timer or socket suffix.
    pub unit: String,
    /// Whether the unit is enabled.
    pub enabled: bool,
    /// Desired terminal state.
    pub state: UnitState,
    /// Time for the unit to reach its terminal state.
    pub budget_ms: u64,
}

/// The longest settle budget an order may give.
const MAX_BUDGET_MS: u64 = 300_000;

/// The shortest: each `systemctl` call is bounded in whole seconds, so a budget under one second cannot be kept.
const MIN_BUDGET_MS: u64 = 1_000;

/// How often a settling unit is read again.
const INTERVAL: Duration = Duration::from_millis(250);

/// The requested terminal state of a unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(test, derive(Deserialize), serde(rename_all = "snake_case"))]
#[non_exhaustive]
pub enum UnitState {
    /// The unit is active.
    Running,
    /// The unit is inactive.
    Stopped,
}

/// Reads the unit once it has settled, changes only what differs, waits for it to settle again, reads it back, and answers
/// how many changes it made. A transitional state never counts as the terminal one asked for.
///
/// # Errors
///
/// `host.input_invalid` for a unit name, budget or field outside the admitted shape, and `unit.ensure_failed` for a failed
/// change, a unit still in transition when its budget ends, or a read-back that differs.
pub fn unit_ensure(system: &impl System, input: &UnitEnsure) -> Result<Changes, Failure> {
    if !UNIT.is_match(&input.unit)
        || input.unit.starts_with('-')
        || input.budget_ms < MIN_BUDGET_MS
        || input.budget_ms > MAX_BUDGET_MS
    {
        return Err(invalid("unit"));
    }
    plain(system, input).map(|count| Changes { count })
}

/// One deadline, `--no-block` starts and stops, and a poll until the unit has settled.
fn plain(system: &impl System, input: &UnitEnsure) -> Result<u32, Failure> {
    let failed = |detail: String| Failure::new("unit.ensure_failed", detail);
    // The budget bounds the whole action: every call gets at most the time left, and a start or stop does not wait on the
    // unit (`--no-block`); the action polls the unit itself.
    let deadline = system.now() + Duration::from_millis(input.budget_ms);
    let systemctl = |args: &[&str]| {
        let left = deadline.saturating_duration_since(system.now());
        let seconds = u32::try_from(left.as_secs() + u64::from(left.subsec_nanos() > 0))
            .unwrap_or(u32::MAX)
            .max(1);
        system.run(
            seconds,
            &[
                strings(&["/usr/bin/systemctl"]),
                strings(args),
                vec![input.unit.clone()],
            ]
            .concat(),
        )
    };
    let settled = || -> Result<(bool, bool, bool), String> {
        loop {
            let (enabled, active, was_failed) = observe(&systemctl)?;
            match active {
                Active::Running => return Ok((enabled, true, was_failed)),
                Active::Stopped => return Ok((enabled, false, was_failed)),
                Active::Transitional(state) if system.now() >= deadline => {
                    return Err(format!("{} still {state} after its budget", input.unit))
                }
                Active::Transitional(_) => {
                    system.sleep(INTERVAL.min(deadline.saturating_duration_since(system.now())));
                }
            }
        }
    };
    let want_running = input.state == UnitState::Running;
    let mut changes = 0;
    let (enabled, running, _) = settled().map_err(failed)?;
    if enabled != input.enabled {
        systemctl(&[if input.enabled { "enable" } else { "disable" }]).map_err(failed)?;
        changes += 1;
    }
    if running != want_running {
        systemctl(&[if want_running { "start" } else { "stop" }, "--no-block"]).map_err(failed)?;
        changes += 1;
    }
    // A `--no-block` start or stop is a queued job: until systemd runs it, the unit still reads as it was. The read-back
    // waits within the budget for the ordered state; a start that ends `failed` fails at once.
    loop {
        let (enabled, running, still_failed) = settled().map_err(failed)?;
        if (enabled, running) == (input.enabled, want_running) {
            break;
        }
        if (want_running && still_failed) || system.now() >= deadline {
            return Err(failed(format!("{} read-back", input.unit)));
        }
        system.sleep(INTERVAL.min(deadline.saturating_duration_since(system.now())));
    }
    Ok(changes)
}

/// A unit's activity as systemd reports it.
enum Active {
    Running,
    Stopped,
    /// `activating`, `deactivating` or any state systemd reports between the two.
    Transitional(String),
}

/// Whether the unit is enabled, and its activity, as systemd reports it. Only a reported state counts, `not-found`
/// included; a unit that cannot be read fails, so an unread state never passes for a stopped one.
fn observe(
    systemctl: &impl Fn(&[&str]) -> Result<String, String>,
) -> Result<(bool, Active, bool), String> {
    let shown = systemctl(&["show", "--property=LoadState,UnitFileState,ActiveState"])?;
    let value = |name: &str| {
        shown
            .lines()
            .find_map(|line| {
                line.strip_prefix(name)
                    .and_then(|rest| rest.strip_prefix('='))
            })
            .map(str::trim)
    };
    let (Some(load), Some(active)) = (value("LoadState"), value("ActiveState")) else {
        return Err("systemd gave no state".to_owned());
    };
    if !matches!(load, "loaded" | "not-found" | "masked") {
        return Err(format!("unit load state {load}"));
    }
    let enabled = matches!(
        value("UnitFileState").unwrap_or_default(),
        "enabled" | "enabled-runtime"
    );
    let failed = active == "failed";
    let active = match active {
        "active" | "reloading" => Active::Running,
        "inactive" | "failed" => Active::Stopped,
        other => Active::Transitional(other.to_owned()),
    };
    Ok((enabled, active, failed))
}

/// The order for [`manager_ensure`]: the manager has reloaded, within `budget_ms`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ManagerInput {
    reloaded: bool,
    budget_ms: u64,
}

/// `systemd.manager.ensure`: the one systemd manager on this machine has loaded its unit files.
///
/// The order `reloaded: true` is the desired state. The read is `systemctl show --property=Id --property=NeedDaemonReload -- '*'`,
/// which lists units the manager already holds. One `NeedDaemonReload=yes` runs `systemctl daemon-reload` once. The read after
/// it must be all `no`. A repeat finds `no` and answers 0. It never starts or restarts a service.
///
/// # Errors
///
/// `host.input_invalid` when `reloaded` is not `true` or the budget is outside 1 s to 300 s. `manager.ensure_failed` when a
/// call fails, outlasts the budget, or the show is not `NeedDaemonReload=yes` or `no` for each unit. `manager.state_mismatch`
/// when a unit still needs a reload after the read-back.
pub fn manager_ensure(system: &impl System, input: &serde_json::Value) -> Result<u32, Failure> {
    if input
        .get("reloaded")
        .is_some_and(serde_json::Value::is_null)
        || input
            .get("budget_ms")
            .is_some_and(serde_json::Value::is_null)
    {
        return Err(invalid("reloaded"));
    }
    let input: ManagerInput = parse(input)?;
    if !input.reloaded || input.budget_ms < MIN_BUDGET_MS || input.budget_ms > MAX_BUDGET_MS {
        return Err(invalid("reloaded"));
    }
    let limit = Duration::from_millis(input.budget_ms);
    let run = |argv: &[&str]| {
        let exit = system
            .run_for(limit, &strings(argv))
            .map_err(|error| Failure::new("manager.ensure_failed", error))?;
        match exit.code {
            Some(0) => Ok(String::from_utf8_lossy(&exit.stdout).into_owned()),
            Some(124 | 137) => Err(Failure::new(
                "manager.ensure_failed",
                format!(
                    "systemctl {} outlasted {} ms",
                    argv.get(1).copied().unwrap_or("show"),
                    input.budget_ms
                ),
            )),
            _ => Err(Failure::new(
                "manager.ensure_failed",
                String::from_utf8_lossy(&exit.stderr).trim().to_owned(),
            )),
        }
    };
    let show = || {
        needs_reload(&run(&[
            SYSTEMCTL,
            "show",
            "--property=Id",
            "--property=NeedDaemonReload",
            "--",
            "*",
        ])?)
    };
    let mut changes = 0;
    if show()? {
        // `daemon-reload` takes no unit. It reloads the manager and does not start a service.
        run(&[SYSTEMCTL, "daemon-reload"])?;
        changes = 1;
    }
    if show()? {
        return Err(Failure::new(
            "manager.state_mismatch",
            "a unit still needs a daemon reload".to_owned(),
        ));
    }
    Ok(changes)
}

/// Whether any unit the show returned answered `NeedDaemonReload=yes`. A blank line separates units.
fn needs_reload(shown: &str) -> Result<bool, Failure> {
    let bad = || {
        Failure::new(
            "manager.ensure_failed",
            "NeedDaemonReload is missing or not yes or no".to_owned(),
        )
    };
    let mut units = Vec::new();
    let mut id = None;
    let mut need = None;
    for line in shown.lines() {
        let line = line.trim();
        if line.is_empty() {
            if id.is_some() || need.is_some() {
                units.push((id.take(), need.take()));
            }
            continue;
        }
        if let Some(value) = line.strip_prefix("Id=") {
            if id.is_some() {
                return Err(bad());
            }
            id = Some(value.to_owned());
        } else if let Some(value) = line.strip_prefix("NeedDaemonReload=") {
            if need.is_some() || (value != "yes" && value != "no") {
                return Err(bad());
            }
            need = Some(value == "yes");
        } else {
            return Err(bad());
        }
    }
    if id.is_some() || need.is_some() {
        units.push((id.take(), need.take()));
    }
    if units.is_empty() {
        return Err(Failure::new(
            "manager.ensure_failed",
            "systemd gave no reload state".to_owned(),
        ));
    }
    let mut needs = false;
    for (_, need) in units {
        let Some(need) = need else {
            return Err(bad());
        };
        needs |= need;
    }
    Ok(needs)
}
