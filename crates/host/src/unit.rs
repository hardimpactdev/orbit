//! `systemd.unit.ensure`: one unit, enabled or disabled, running or stopped. The unit name comes from input.
//! [`manager_ensure`] (`systemd.manager.ensure`) converges the one systemd manager on the machine: it reloads once when a
//! unit still needs that, and it never starts a service.

use std::sync::LazyLock;

use std::time::Duration;

use crate::{invalid, strings, Changes, Failure, System};
use regex::Regex;

const SYSTEMCTL: &str = "/usr/bin/systemctl";

static UNIT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^[A-Za-z0-9@_.:-]{1,200}\.(service|timer|socket)$").expect("a valid pattern")
});

/// A systemd unit's desired enablement and activity.
#[derive(Debug, Clone, PartialEq, Eq)]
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

/// The shortest settle budget an order may give.
const MIN_BUDGET_MS: u64 = 1_000;

/// The requested terminal state of a unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum UnitState {
    /// The unit is active.
    Running,
    /// The unit is inactive.
    Stopped,
}

/// Converges enablement and activity, waits for systemd's start or stop job, and verifies the result. A stopped service
/// has no queued job or remaining process group.
///
/// # Errors
///
/// `host.input_invalid` for a unit name, budget or field outside the admitted shape, and `unit.ensure_failed` for a failed
/// change, a command that outlasts the budget, or a read-back that differs.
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

fn plain(system: &impl System, input: &UnitEnsure) -> Result<u32, Failure> {
    let failed = |detail: String| Failure::new("unit.ensure_failed", detail);
    let deadline = system.now() + Duration::from_millis(input.budget_ms);
    let systemctl = |args: &[&str]| {
        let left = deadline.saturating_duration_since(system.now());
        let outlasted = || format!("{} exceeded its {} ms budget", input.unit, input.budget_ms);
        if left.as_millis() == 0 {
            return Err(outlasted());
        }
        let mut argv = strings(&[SYSTEMCTL]);
        argv.extend(strings(args));
        argv.extend(strings(&["--", &input.unit]));
        let exit = system.run_for(left, &argv)?;
        if matches!(exit.code, Some(124 | 137)) || system.now() >= deadline {
            return Err(outlasted());
        }
        if exit.success() {
            Ok(exit.stdout())
        } else {
            Err(exit.stderr())
        }
    };

    let before = observe(&systemctl).map_err(failed)?;
    let mut changes = 0;
    if before.enabled != input.enabled {
        systemctl(&[if input.enabled { "enable" } else { "disable" }]).map_err(failed)?;
        changes += 1;
    }
    let state_changed = before.state != Some(input.state);
    match input.state {
        UnitState::Running if state_changed => {
            systemctl(&["start"]).map_err(failed)?;
            changes += 1;
        }
        UnitState::Stopped if before.present || state_changed => {
            // A boot job can start an inactive unit even after disable. A synchronous stop cancels
            // any queued start and waits for systemd to finish stopping the unit.
            systemctl(&["stop"]).map_err(failed)?;
            changes += u32::from(state_changed);
        }
        _ => {}
    }

    let after = observe(&systemctl).map_err(failed)?;
    if (after.enabled, after.state) != (input.enabled, Some(input.state)) {
        return Err(failed(format!("{} read-back", input.unit)));
    }
    Ok(changes)
}

struct UnitStatus {
    present: bool,
    enabled: bool,
    state: Option<UnitState>,
}

/// Reads the state systemd reports, including any job or cgroup that is still present.
fn observe(systemctl: &impl Fn(&[&str]) -> Result<String, String>) -> Result<UnitStatus, String> {
    let shown = systemctl(&[
        "show",
        "--property=LoadState,UnitFileState,ActiveState,Job,ControlGroup",
    ])?;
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
    let has_value = |name| value(name).is_some_and(|value| !value.is_empty());
    let state = match active {
        "active" | "reloading" => Some(UnitState::Running),
        // systemd retains a stopped service's cgroup while its processes are still alive.
        "inactive" | "failed" if !has_value("Job") && !has_value("ControlGroup") => {
            Some(UnitState::Stopped)
        }
        _ => None,
    };
    Ok(UnitStatus {
        present: load != "not-found",
        enabled,
        state,
    })
}

/// The time budget for converging the systemd manager.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ManagerEnsure {
    /// Time allowed for each systemctl call, in milliseconds.
    pub budget_ms: u64,
}

/// Loads unit files when any loaded unit reports that it needs a daemon reload.
///
/// A repeat makes no changes. The manager reload leaves service activity alone.
///
/// # Errors
///
/// Returns `host.input_invalid` for a budget outside 1 to 300 seconds, `manager.ensure_failed`
/// when a command or state read fails, or `manager.state_mismatch` if a reload remains necessary.
pub fn manager_ensure(system: &impl System, input: &ManagerEnsure) -> Result<Changes, Failure> {
    if !(MIN_BUDGET_MS..=MAX_BUDGET_MS).contains(&input.budget_ms) {
        return Err(invalid("manager budget"));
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
        // `--all` includes loaded inactive units (e.g. stopped enabled services and timer targets)
        // that `systemctl show -- *` otherwise omits even when `NeedDaemonReload=yes`.
        needs_reload(&run(&[
            SYSTEMCTL,
            "show",
            "--all",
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
    Ok(Changes { count: changes })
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
