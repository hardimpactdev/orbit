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
/// `inactive`). A `failed` unit is neither, and `enabled-runtime` is not `enabled`. Without a state only the boot policy
/// converges. A timer's reads must answer its next elapse.
///
/// # Errors
///
/// `host.input_invalid` for `final_stop` without `state: stopped`; `unit.missing` for a first read that is not `loaded`;
/// `unit.apply_failed` for a failed first read or change, or a unit still in transition when its budget ends;
/// `unit.stop_failed` for a failed final stop; `unit.read_failed` for a failed read-back or one that leaves a property
/// out; `unit.state_mismatch` for a read-back that differs.
fn strict(system: &impl System, input: &Input) -> Result<Ensured, Failure> {
    let final_stop = input.final_stop == Some(true);
    if final_stop && input.state != Some(State::Stopped) {
        return Err(invalid("final_stop"));
    }
    let unit = Unit { system, name: &input.unit, deadline: system.now() + Duration::from_millis(input.budget_ms) };
    let call = |code: &'static str| move |call: Call| call.into_failure(code, code, &input.unit);
    let before = settled(&unit, "unit.apply_failed")?;
    if before.load != "loaded" {
        return Err(Failure::new("unit.missing", format!("{} load state {}", input.unit, before.load)));
    }
    let file = if input.enabled { "enabled" } else { "disabled" };
    let active = input.state.map(|state| if state == State::Running { "active" } else { "inactive" });
    let mut changes = 0;
    if before.file != file {
        unit.systemctl(&[if input.enabled { "enable" } else { "disable" }]).map_err(call("unit.apply_failed"))?;
        changes += 1;
    }
    if let Some(active) = active.filter(|active| before.active != *active) {
        unit.systemctl(&[if active == "active" { "start" } else { "stop" }, "--no-block"]).map_err(call("unit.apply_failed"))?;
        changes += 1;
    }
    if final_stop {
        // A plain stop after the converge, every time, so a unit that came back stops again. It counts no change.
        unit.systemctl(&["stop", "--no-block"]).map_err(call("unit.stop_failed"))?;
    }
    let after = settled(&unit, "unit.read_failed")?;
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

/// A unit's properties from one strict read. `next_elapse` is absent for a unit that is not a timer when systemd omits it.
struct Shown {
    load: String,
    active: String,
    file: String,
    next_elapse: Option<String>,
}

/// Reads the unit until it is not transitional: `active`, `inactive`, `failed`, or not loaded. A failed read, or one that
/// leaves out `LoadState`, `ActiveState`, `UnitFileState` or a timer's `NextElapseUSecRealtime`, is `code`; a unit still in
/// transition when the budget ends is `unit.apply_failed`.
fn settled<S: System>(unit: &Unit<'_, S>, code: &'static str) -> Result<Shown, Failure> {
    let timer = unit.name.rsplit('.').next() == Some("timer");
    loop {
        let shown = unit
            .systemctl(&["show", "--property=LoadState,ActiveState,UnitFileState,NextElapseUSecRealtime"])
            .map_err(|call| call.into_failure(code, code, unit.name))?;
        let value = |name: &str| shown.lines().find_map(|line| line.strip_prefix(name).and_then(|rest| rest.strip_prefix('='))).map(|value| value.trim().to_owned());
        let next_elapse = value("NextElapseUSecRealtime");
        let (Some(load), Some(active), Some(file)) = (value("LoadState"), value("ActiveState"), value("UnitFileState")) else {
            return Err(Failure::new(code, format!("{}: systemd left a property out", unit.name)));
        };
        if timer && next_elapse.is_none() {
            return Err(Failure::new(code, format!("{}: systemd left NextElapseUSecRealtime out", unit.name)));
        }
        if load != "loaded" || matches!(active.as_str(), "active" | "inactive" | "failed") {
            return Ok(Shown { load, active, file, next_elapse });
        }
        unit.system.sleep(INTERVAL.min(unit.left()));
        if unit.left().is_zero() {
            return Err(Failure::new("unit.apply_failed", format!("{} still {active} after its budget", unit.name)));
        }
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
