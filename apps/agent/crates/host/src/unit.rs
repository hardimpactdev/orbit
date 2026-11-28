//! `systemd.unit.ensure`: one unit, enabled or disabled, running or stopped. Lifted from `Site::php_unit` of the route
//! family; the unit name comes from input. `strict` keeps the process family's rules: exact states, one code per phase, a
//! final stop, a reported read-back, and a boot policy alone.

use std::sync::LazyLock;

use std::time::Duration;

use regex::Regex;
use serde::Deserialize;

use crate::unit_once::{Call, Unit};
use crate::{invalid, parse, strings, Failure, System};

static UNIT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9@_.:-]{1,200}\.(service|timer|socket)$").expect("a valid pattern"));

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    unit: String,
    enabled: bool,
    /// Optional only with `strict`, which then converges the boot policy alone.
    #[serde(default)]
    state: Option<State>,
    /// How long the unit may take to leave a transitional state (`activating`, `deactivating`) and settle.
    budget_ms: u64,
    #[serde(default)]
    strict: bool,
    /// Only with `strict`: answer the read-back as output.
    #[serde(default)]
    report: Option<bool>,
    /// Only with `strict` and `state: stopped`: one more stop after the converge, on every run.
    #[serde(default)]
    final_stop: Option<bool>,
}

/// The fields the positional form takes: `unit`, `enabled`, `state` and `budget_ms`.
const POSITIONAL: usize = 4;

/// The longest settle budget an order may give.
const MAX_BUDGET_MS: u64 = 300_000;

/// The shortest: each `systemctl` call is bounded in whole seconds, so a budget under one second cannot be kept.
const MIN_BUDGET_MS: u64 = 1_000;

/// How often a settling unit is read again.
const INTERVAL: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum State {
    Running,
    Stopped,
}

/// What `systemd.unit.ensure` answers: its changes, and with `report` the read-back as JSON output.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Ensured {
    /// How many changes it made.
    pub changes: u32,
    /// `{changes, load_state, active_state, unit_file_state, next_elapse}` when the order asked for `report`.
    pub report: Option<String>,
}

/// [`unit_ensure_answer`]'s changes.
///
/// # Errors
///
/// As [`unit_ensure_answer`].
pub fn unit_ensure(system: &impl System, input: &serde_json::Value) -> Result<u32, Failure> {
    unit_ensure_answer(system, input).map(|ensured| ensured.changes)
}

/// Reads the unit once it has settled, changes only what differs, waits for it to settle again, reads it back, and answers
/// how many changes it made. A transitional state never counts as the terminal one asked for. With `strict`, see
/// [`strict`].
///
/// # Errors
///
/// `host.input_invalid` for a unit name, budget or field outside the admitted shape, and `unit.ensure_failed` for a failed
/// change, a unit still in transition when its budget ends, or a read-back that differs. A strict order answers its own codes.
pub fn unit_ensure_answer(system: &impl System, input: &serde_json::Value) -> Result<Ensured, Failure> {
    // `null` is not absence: only an omitted field takes its default. The positional form keeps its four fields, so a
    // new field is only ever named.
    if ["state", "report", "final_stop"].iter().any(|field| input.get(field).is_some_and(serde_json::Value::is_null))
        || input.as_array().is_some_and(|fields| fields.len() > POSITIONAL)
    {
        return Err(invalid("state, report and final_stop"));
    }
    let input: Input = parse(input)?;
    if !UNIT.is_match(&input.unit) || input.unit.starts_with('-') || input.budget_ms < MIN_BUDGET_MS || input.budget_ms > MAX_BUDGET_MS {
        return Err(invalid("unit"));
    }
    if input.strict {
        return strict(system, &input);
    }
    let (Some(state), None, None) = (input.state, input.report, input.final_stop) else {
        return Err(invalid("state, report and final_stop"));
    };
    let failed = |detail: String| Failure::new("unit.ensure_failed", detail);
    // The budget bounds the whole action: every call gets at most the time left, and a start or stop does not wait on the
    // unit (`--no-block`); the action polls the unit itself.
    let deadline = system.now() + Duration::from_millis(input.budget_ms);
    let systemctl = |args: &[&str]| {
        let left = deadline.saturating_duration_since(system.now());
        let seconds = u32::try_from(left.as_secs() + u64::from(left.subsec_nanos() > 0)).unwrap_or(u32::MAX).max(1);
        system.run(seconds, &[strings(&["/usr/bin/systemctl"]), strings(args), vec![input.unit.clone()]].concat())
    };
    let settled = || -> Result<(bool, bool), String> {
        loop {
            let (enabled, active) = observe(&systemctl)?;
            match active {
                Active::Running => return Ok((enabled, true)),
                Active::Stopped => return Ok((enabled, false)),
                Active::Transitional(state) if system.now() >= deadline => return Err(format!("{} still {state} after its budget", input.unit)),
                Active::Transitional(_) => system.sleep(INTERVAL.min(deadline.saturating_duration_since(system.now()))),
            }
        }
    };
    let want_running = state == State::Running;
    let mut changes = 0;
    let (enabled, running) = settled().map_err(failed)?;
    if enabled != input.enabled {
        systemctl(&[if input.enabled { "enable" } else { "disable" }]).map_err(failed)?;
        changes += 1;
    }
    if running != want_running {
        systemctl(&[if want_running { "start" } else { "stop" }, "--no-block"]).map_err(failed)?;
        changes += 1;
    }
    if settled().map_err(failed)? != (input.enabled, want_running) {
        return Err(failed(format!("{} read-back", input.unit)));
    }
    Ok(Ensured { changes, report: None })
}

/// The process family's unit rules: the unit must be `loaded` before any change, and the read-back must be `loaded` with the
/// exact `UnitFileState` (`enabled` or `disabled`) and, when the order names a state, the exact `ActiveState` (`active` or
/// `inactive`). A `failed` unit is neither, and `enabled-runtime` is not `enabled`. A start or a stop waits for its job, as
/// the old action did: a blocking `systemctl start|stop -- <unit>` bounded by what is left of the budget. The final stop is
/// dispatched with `--no-block` once that job has finished, and the read-back waits for the unit to settle. Without a state
/// only the boot policy converges, and the activity is reported as found, never waited for. `NextElapseUSecRealtime` is read,
/// and required, only with `report`.
///
/// # Errors
///
/// `host.input_invalid` for a present `final_stop` without `state: stopped`; `unit.missing` for a first read that is not
/// `loaded`; `unit.apply_failed` for a failed first read or change, a job that fails or outlasts the budget, or a unit still
/// in transition when the budget ends; `unit.stop_failed` for a final stop systemd did not accept; `unit.read_failed` for a failed read-back
/// or one that leaves a property out; `unit.state_mismatch` for a read-back that differs.
fn strict(system: &impl System, input: &Input) -> Result<Ensured, Failure> {
    if input.final_stop.is_some() && input.state != Some(State::Stopped) {
        return Err(invalid("final_stop"));
    }
    let unit = Unit { system, name: &input.unit, deadline: system.now() + Duration::from_millis(input.budget_ms) };
    let call = |code: &'static str| move |call: Call| call.into_failure(code, code, &input.unit);
    let before = settled(&unit, input, Phase::First)?;
    let file = if input.enabled { "enabled" } else { "disabled" };
    let active = input.state.map(|state| if state == State::Running { "active" } else { "inactive" });
    let mut changes = 0;
    if before.file != file {
        unit.systemctl(&[if input.enabled { "enable" } else { "disable" }]).map_err(call("unit.apply_failed"))?;
        changes += 1;
    }
    if let Some(active) = active.filter(|active| before.active != *active) {
        // Blocking: systemctl answers once the job has finished, and fails when it failed.
        unit.systemctl(&[if active == "active" { "start" } else { "stop" }]).map_err(call("unit.apply_failed"))?;
        changes += 1;
    }
    if input.final_stop == Some(true) {
        // A plain stop after the converge's job has finished, every time, so a unit that came back stops again. It counts
        // no change, and is only queued: the read-back waits for the unit to settle within the budget.
        unit.systemctl(&["stop", "--no-block"]).map_err(call("unit.stop_failed"))?;
    }
    let after = settled(&unit, input, Phase::Back)?;
    if after.load != "loaded" || after.file != file || active.is_some_and(|active| after.active != active) {
        return Err(Failure::new(
            "unit.state_mismatch",
            format!("{}: LoadState={} ActiveState={} UnitFileState={}", input.unit, after.load, after.active, after.file),
        ));
    }
    let report = (input.report == Some(true)).then(|| {
        serde_json::json!({
            "changes": changes,
            "load_state": after.load,
            "active_state": after.active,
            "unit_file_state": after.file,
            "next_elapse": after.next_elapse.unwrap_or_default(),
        })
        .to_string()
    });
    Ok(Ensured { changes, report })
}

/// Which strict read: the first, before any change, or the read-back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    First,
    Back,
}

/// A unit's properties from one strict read. `next_elapse` is read only with `report`.
struct Shown {
    load: String,
    active: String,
    file: String,
    next_elapse: Option<String>,
}

/// Reads the unit; with a state asked for, until it is not in transition: `active`, `inactive`, `failed`, or not loaded.
///
/// A first read whose `LoadState` is not `loaded` is `unit.missing` before any other property counts. A failed read, or one
/// that leaves out `LoadState`, `ActiveState`, `UnitFileState` or, for the read-back with `report`, `NextElapseUSecRealtime`,
/// is `unit.apply_failed` first and `unit.read_failed` back. A transition the budget ends in is `unit.apply_failed`, whether
/// the deadline falls in the wait or in the next read.
fn settled<S: System>(unit: &Unit<'_, S>, input: &Input, phase: Phase) -> Result<Shown, Failure> {
    let code = if phase == Phase::First { "unit.apply_failed" } else { "unit.read_failed" };
    let next = phase == Phase::Back && input.report == Some(true);
    let properties = if next { "--property=LoadState,ActiveState,UnitFileState,NextElapseUSecRealtime" } else { "--property=LoadState,ActiveState,UnitFileState" };
    let still = |state: &str| Failure::new("unit.apply_failed", format!("{} still {state} after its budget", unit.name));
    let mut seen: Option<String> = None;
    loop {
        let shown = match unit.systemctl(&["show", properties]) {
            Ok(shown) => shown,
            Err(Call::Late) if seen.is_some() => return Err(still(seen.as_deref().unwrap_or_default())),
            Err(call) => return Err(call.into_failure(code, code, unit.name)),
        };
        let value = |name: &str| shown.lines().find_map(|line| line.strip_prefix(name).and_then(|rest| rest.strip_prefix('='))).map(|value| value.trim().to_owned());
        let load = value("LoadState");
        if let Some(load) = load.as_deref().filter(|load| phase == Phase::First && *load != "loaded") {
            return Err(Failure::new("unit.missing", format!("{} load state {load}", unit.name)));
        }
        let next_elapse = value("NextElapseUSecRealtime");
        let (Some(load), Some(active), Some(file)) = (load, value("ActiveState"), value("UnitFileState")) else {
            return Err(Failure::new(code, format!("{}: systemd left a property out", unit.name)));
        };
        if next && next_elapse.is_none() {
            return Err(Failure::new(code, format!("{}: systemd left NextElapseUSecRealtime out", unit.name)));
        }
        if input.state.is_none() || load != "loaded" || matches!(active.as_str(), "active" | "inactive" | "failed") {
            return Ok(Shown { load, active, file, next_elapse });
        }
        unit.system.sleep(INTERVAL.min(unit.left()));
        if unit.left().is_zero() {
            return Err(still(&active));
        }
        seen = Some(active);
    }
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
fn observe(systemctl: &impl Fn(&[&str]) -> Result<String, String>) -> Result<(bool, Active), String> {
    let shown = systemctl(&["show", "--property=LoadState,UnitFileState,ActiveState"])?;
    let value = |name: &str| shown.lines().find_map(|line| line.strip_prefix(name).and_then(|rest| rest.strip_prefix('='))).map(str::trim);
    let (Some(load), Some(active)) = (value("LoadState"), value("ActiveState")) else {
        return Err("systemd gave no state".to_owned());
    };
    if !matches!(load, "loaded" | "not-found" | "masked") {
        return Err(format!("unit load state {load}"));
    }
    let enabled = matches!(value("UnitFileState").unwrap_or_default(), "enabled" | "enabled-runtime");
    let active = match active {
        "active" | "reloading" => Active::Running,
        "inactive" | "failed" => Active::Stopped,
        other => Active::Transitional(other.to_owned()),
    };
    Ok((enabled, active))
}
