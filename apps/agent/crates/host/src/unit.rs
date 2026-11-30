//! `systemd.unit.ensure`: one unit, enabled or disabled, running or stopped. Lifted from `Site::php_unit` of the route
//! family; the unit name comes from input. `strict` keeps the process family's rules: exact states, one code per phase, a
//! final stop, a reported read-back, and a boot policy alone. A strict order may take `at`: the same calls run inside one
//! running Incus instance on the Node, as root through `incus exec`, and a unit systemd reports with `NeedDaemonReload=yes`
//! there is loaded again with `systemctl daemon-reload` before its first read counts.

use std::sync::LazyLock;

use std::time::Duration;

use regex::Regex;
use serde::Deserialize;

use crate::at::At;
use crate::{invalid, parse, strings, Failure, System};

const SYSTEMCTL: &str = "/usr/bin/systemctl";

static UNIT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9@_.:-]{1,200}\.(service|timer|socket)$").expect("a valid pattern"));

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    unit: String,
    enabled: bool,
    /// Optional only with `strict`, which then converges the boot policy alone.
    #[serde(default)]
    state: Option<State>,
    /// How long the unit may take to leave a transitional state (`activating`, `deactivating`) and settle. With `strict`,
    /// how long each `systemctl` call may take.
    budget_ms: u64,
    #[serde(default)]
    strict: bool,
    /// Only with `strict`: answer the read-back as output.
    #[serde(default)]
    report: Option<bool>,
    /// Only with `strict` and `state: stopped`: one more blocking stop after the converge, on every run.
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
    let (input, at) = crate::at::take(input)?;
    let input: Input = parse(&input)?;
    if at.is_some() && !input.strict {
        return Err(invalid("at takes strict"));
    }
    if !UNIT.is_match(&input.unit) || input.unit.starts_with('-') || input.budget_ms < MIN_BUDGET_MS || input.budget_ms > MAX_BUDGET_MS {
        return Err(invalid("unit"));
    }
    if input.strict {
        return strict(system, &input, at.as_ref());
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

/// The process family's unit rules, as `process.ensure_state` and `schedule.ensure_timer` keep them. Each call is its own
/// `systemctl ... -- <unit>` in the executor's environment, bounded by `budget_ms` alone; no deadline spans the order, and
/// nothing waits for a transition.
/// The first read is taken as found: it must answer `LoadState`, `ActiveState`, `SubState` and `UnitFileState` and, with
/// `report`, `NextElapseUSecRealtime`, and then be `loaded`. Only an exact differing `UnitFileState` (`enabled` or `disabled`)
/// changes the boot policy, and only an exact differing `ActiveState` (`active` or `inactive`) runs a blocking start or stop,
/// so an `activating` unit stops at once. `final_stop` runs one more blocking stop. One read-back must answer the same
/// properties and be `loaded` with the exact `UnitFileState` and, when the order names a state, the exact `ActiveState`.
/// Without a state only the boot policy converges, and the activity is reported as found.
///
/// # Errors
///
/// `host.input_invalid` for a present `final_stop` without `state: stopped`; `unit.apply_failed` for a failed or incomplete
/// first read, or a change that fails or outlasts `budget_ms`; `unit.missing` for a complete first read that is not `loaded`;
/// `unit.stop_failed` for a final stop that fails or outlasts `budget_ms`; `unit.read_failed` for a failed or incomplete
/// read-back; `unit.state_mismatch` for a read-back that differs.
///
/// With `at`, `incus query` first reads the instance as running, else `unit.apply_failed`; every call then runs inside it
/// through [`At::exec`] with the same limit, and the reads also ask for `NeedDaemonReload`. A first read that answers `yes`
/// runs `systemctl daemon-reload` once, counted as a change, and the read after it is the one taken as found.
fn strict(system: &impl System, input: &Input, at: Option<&At>) -> Result<Ensured, Failure> {
    if input.final_stop.is_some() && input.state != Some(State::Stopped) {
        return Err(invalid("final_stop"));
    }
    let limit = Duration::from_millis(input.budget_ms);
    // Each call gets the whole limit to itself, in the executor's own environment, as each of the process family's calls got
    // `timeout 20`. Only `timeout`'s exit says whether the limit ended the call: a late wakeup after an answer is the answer.
    let run = |argv: Vec<String>, code: &'static str| system.run_for(limit, &at.map_or_else(|| argv.clone(), |at| at.exec(limit, &argv))).map_err(|error| Failure::new(code, error));
    let systemctl = |args: &[&str], code: &'static str| {
        let exit = run([strings(&[SYSTEMCTL]), strings(args), strings(&["--", &input.unit])].concat(), code)?;
        match exit.code {
            Some(0) => Ok(String::from_utf8_lossy(&exit.stdout).into_owned()),
            // `timeout` exits 124 when the limit ended the call, and 137 when it had to kill it.
            Some(124 | 137) => Err(Failure::new(code, format!("{}: systemctl {} outlasted {} ms", input.unit, args[0], input.budget_ms))),
            _ => Err(Failure::new(code, String::from_utf8_lossy(&exit.stderr).trim().to_owned())),
        }
    };
    let mut changes = 0;
    if let Some(at) = at {
        let exit = system.run_for(limit, &at.state()).map_err(|error| Failure::new("unit.apply_failed", error))?;
        if exit.code != Some(0) {
            return Err(Failure::new("unit.apply_failed", String::from_utf8_lossy(&exit.stderr).trim().to_owned()));
        }
        at.running(&String::from_utf8_lossy(&exit.stdout)).map_err(|detail| Failure::new("unit.apply_failed", detail))?;
    }
    let mut before = shown(&systemctl, input, at, "unit.apply_failed")?;
    if before.reload {
        // `daemon-reload` takes no unit: systemd loads every changed unit file again.
        let exit = run(strings(&[SYSTEMCTL, "daemon-reload"]), "unit.apply_failed")?;
        if exit.code != Some(0) {
            return Err(Failure::new("unit.apply_failed", format!("{}: daemon-reload exited {:?}", input.unit, exit.code)));
        }
        changes += 1;
        before = shown(&systemctl, input, at, "unit.apply_failed")?;
    }
    if before.load != "loaded" {
        return Err(Failure::new("unit.missing", format!("{} load state {}", input.unit, before.load)));
    }
    let file = if input.enabled { "enabled" } else { "disabled" };
    let active = input.state.map(|state| if state == State::Running { "active" } else { "inactive" });
    if before.file != file {
        systemctl(&[if input.enabled { "enable" } else { "disable" }], "unit.apply_failed")?;
        changes += 1;
    }
    if let Some(active) = active.filter(|active| before.active != *active) {
        // Blocking: systemctl answers once the job has finished, and fails when it failed.
        systemctl(&[if active == "active" { "start" } else { "stop" }], "unit.apply_failed")?;
        changes += 1;
    }
    if input.final_stop == Some(true) {
        // A plain stop after the converge, every time, so a unit that came back stops again. It waits for its job, as the
        // converge's stop does, and counts no change.
        systemctl(&["stop"], "unit.stop_failed")?;
    }
    let after = shown(&systemctl, input, at, "unit.read_failed")?;
    // With `at`, convergence also needs systemd to have loaded the unit file as it is now.
    if after.load != "loaded" || after.file != file || active.is_some_and(|active| after.active != active) || after.reload {
        return Err(Failure::new(
            "unit.state_mismatch",
            format!("{}: LoadState={} ActiveState={} SubState={} UnitFileState={}", input.unit, after.load, after.active, after.sub, after.file),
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

/// A unit's properties from one strict read. `next_elapse` is required only with `report`.
struct Shown {
    load: String,
    active: String,
    sub: String,
    file: String,
    next_elapse: Option<String>,
    /// `NeedDaemonReload=yes`, read only with `at`.
    reload: bool,
}

/// One strict read, the process family's `systemctl show`. A failed read, or one that leaves out `LoadState`,
/// `ActiveState`, `SubState`, `UnitFileState` or, with `report`, `NextElapseUSecRealtime`, is `code`. With `at`, the read
/// also asks for `NeedDaemonReload`.
fn shown(systemctl: &impl Fn(&[&str], &'static str) -> Result<String, Failure>, input: &Input, at: Option<&At>, code: &'static str) -> Result<Shown, Failure> {
    let mut properties = vec!["show", "--property=LoadState", "--property=ActiveState", "--property=SubState", "--property=UnitFileState", "--property=NextElapseUSecRealtime"];
    if at.is_some() {
        properties.push("--property=NeedDaemonReload");
    }
    let shown = systemctl(&properties, code)?;
    let value = |name: &str| shown.lines().find_map(|line| line.strip_prefix(name).and_then(|rest| rest.strip_prefix('='))).map(|value| value.trim().to_owned());
    let next_elapse = value("NextElapseUSecRealtime");
    // With `at`, the property is required and must be one systemd's two answers.
    let reload = match (at.is_some(), value("NeedDaemonReload").as_deref()) {
        (false, _) | (true, Some("no")) => false,
        (true, Some("yes")) => true,
        (true, _) => return Err(Failure::new(code, format!("{}: NeedDaemonReload is missing or not yes or no", input.unit))),
    };
    match (value("LoadState"), value("ActiveState"), value("SubState"), value("UnitFileState")) {
        (Some(load), Some(active), Some(sub), Some(file)) if input.report != Some(true) || next_elapse.is_some() => Ok(Shown { load, active, sub, file, next_elapse, reload }),
        _ => Err(Failure::new(code, format!("{}: systemd left a property out", input.unit))),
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
