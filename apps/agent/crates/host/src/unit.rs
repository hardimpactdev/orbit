//! `systemd.unit.ensure`: one unit, enabled or disabled, running or stopped. Lifted from `Site::php_unit` of the route
//! family; the unit name comes from input. `strict` keeps the process family's rules: exact states, one code per phase, a
//! final stop, a reported read-back, and a boot policy alone. A strict order may take `at`: the same calls run inside one
//! running Incus instance on the Node, as root through `incus exec`, and a unit systemd reports with `NeedDaemonReload=yes`
//! there is loaded again with `systemctl daemon-reload` before its first read counts.
//!
//! `reset_failed` clears one unit's failed state and does not start it. `try_restart` restarts one pinned run of a loaded
//! active unit and leaves every other unit as it is. [`manager_ensure`] (`systemd.manager.ensure`) converges the one
//! systemd manager on the machine: it reloads the manager once when a unit still needs that, and it never starts a service.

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
    /// Clear `ActiveState=failed` with `systemctl reset-failed`. It does not start the unit.
    #[serde(default)]
    reset_failed: Option<bool>,
    /// Restart the pinned run with `systemctl try-restart`, and leave a unit that is not that run as it is.
    #[serde(default)]
    try_restart: Option<bool>,
    /// The `InvocationID` `try_restart` still has to replace. Required with `try_restart`, and only then.
    #[serde(default)]
    from_invocation: Option<String>,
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
    if ["state", "report", "final_stop", "reset_failed", "try_restart", "from_invocation"]
        .iter()
        .any(|field| input.get(field).is_some_and(serde_json::Value::is_null))
        || input.as_array().is_some_and(|fields| fields.len() > POSITIONAL)
    {
        return Err(invalid("state, report, final_stop, reset_failed, try_restart and from_invocation"));
    }
    let (input, at) = crate::at::take(input)?;
    let input: Input = parse(&input)?;
    if at.is_some() && !input.strict {
        return Err(invalid("at takes strict"));
    }
    if !UNIT.is_match(&input.unit) || input.unit.starts_with('-') || input.budget_ms < MIN_BUDGET_MS || input.budget_ms > MAX_BUDGET_MS {
        return Err(invalid("unit"));
    }
    if input.from_invocation.is_some() != (input.try_restart == Some(true)) {
        return Err(invalid("try_restart"));
    }
    if input.try_restart == Some(true) {
        if at.is_some() || input.strict || input.state.is_some() || input.report.is_some() || input.final_stop.is_some() {
            return Err(invalid("try_restart"));
        }
        let Some(invocation) = input.from_invocation.as_deref() else {
            return Err(invalid("try_restart"));
        };
        if invocation.contains(['\n', '\r', '\0']) || invocation.len() > 128 {
            return Err(invalid("from_invocation"));
        }
        return try_restart(system, &input, invocation);
    }
    if input.strict {
        return strict(system, &input, at.as_ref());
    }
    let (Some(state), None, None) = (input.state, input.report, input.final_stop) else {
        return Err(invalid("state, report and final_stop"));
    };
    plain(system, &input, state)
}

/// The non-strict converge: one deadline, `--no-block` starts and stops, and a poll until the unit has settled.
fn plain(system: &impl System, input: &Input, state: State) -> Result<Ensured, Failure> {
    let failed = |detail: String| Failure::new("unit.ensure_failed", detail);
    // The budget bounds the whole action: every call gets at most the time left, and a start or stop does not wait on the
    // unit (`--no-block`); the action polls the unit itself.
    let deadline = system.now() + Duration::from_millis(input.budget_ms);
    let systemctl = |args: &[&str]| {
        let left = deadline.saturating_duration_since(system.now());
        let seconds = u32::try_from(left.as_secs() + u64::from(left.subsec_nanos() > 0)).unwrap_or(u32::MAX).max(1);
        system.run(seconds, &[strings(&["/usr/bin/systemctl"]), strings(args), vec![input.unit.clone()]].concat())
    };
    let settled = || -> Result<(bool, bool, bool, bool), String> {
        loop {
            let (enabled, active, was_failed, loaded) = observe(&systemctl)?;
            match active {
                Active::Running => return Ok((enabled, true, was_failed, loaded)),
                Active::Stopped => return Ok((enabled, false, was_failed, loaded)),
                Active::Transitional(state) if system.now() >= deadline => return Err(format!("{} still {state} after its budget", input.unit)),
                Active::Transitional(_) => system.sleep(INTERVAL.min(deadline.saturating_duration_since(system.now()))),
            }
        }
    };
    let want_running = state == State::Running;
    let mut changes = 0;
    let (enabled, running, was_failed, loaded) = settled().map_err(failed)?;
    if input.reset_failed == Some(true) && was_failed {
        // `reset-failed` clears the failed state and does not start the unit.
        systemctl(&["reset-failed"]).map_err(failed)?;
        changes += 1;
    }
    // A unit systemd has not loaded cannot be started. The removal order clears its failed state and leaves it absent.
    if input.reset_failed == Some(true) && !loaded {
        if input.enabled || want_running {
            return Err(failed(format!("{} is not loaded", input.unit)));
        }
        let (_, running, was_failed, _) = settled().map_err(failed)?;
        if running || was_failed {
            return Err(failed(format!("{} read-back", input.unit)));
        }
        return Ok(Ensured { changes, report: None });
    }
    if enabled != input.enabled {
        systemctl(&[if input.enabled { "enable" } else { "disable" }]).map_err(failed)?;
        changes += 1;
    }
    if running != want_running {
        systemctl(&[if want_running { "start" } else { "stop" }, "--no-block"]).map_err(failed)?;
        changes += 1;
    }
    let (enabled, running, still_failed, _) = settled().map_err(failed)?;
    // A cleared failure must not still be `failed`. `failed` is stopped for the activity check, so it is compared on its own.
    if (enabled, running) != (input.enabled, want_running) || (input.reset_failed == Some(true) && still_failed) {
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
    if input.reset_failed == Some(true) && before.active == "failed" {
        // Clears the failed state of this unit and does not start it.
        systemctl(&["reset-failed"], "unit.apply_failed")?;
        changes += 1;
        before = shown(&systemctl, input, at, "unit.apply_failed")?;
    }
    if before.load != "loaded" {
        // A removed unit stays absent: reset its failed state and do not enable, start, or stop it.
        if input.reset_failed == Some(true) && !input.enabled && input.state != Some(State::Running) {
            let after = shown(&systemctl, input, at, "unit.read_failed")?;
            let started = matches!(after.active.as_str(), "active" | "activating" | "reloading");
            let stopped = input.state != Some(State::Stopped) || after.active == "inactive";
            if started || after.active == "failed" || !stopped || after.load != before.load {
                return Err(Failure::new("unit.state_mismatch", format!("{}: LoadState={} ActiveState={}", input.unit, after.load, after.active)));
            }
            return Ok(Ensured { changes, report: reported(input, changes, &after) });
        }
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
    Ok(Ensured { changes, report: reported(input, changes, &after) })
}

/// The read-back `report` asks for, or nothing.
fn reported(input: &Input, changes: u32, shown: &Shown) -> Option<String> {
    (input.report == Some(true)).then(|| {
        serde_json::json!({
            "changes": changes,
            "load_state": shown.load,
            "active_state": shown.active,
            "unit_file_state": shown.file,
            "next_elapse": shown.next_elapse.clone().unwrap_or_default(),
        })
        .to_string()
    })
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
fn observe(systemctl: &impl Fn(&[&str]) -> Result<String, String>) -> Result<(bool, Active, bool, bool), String> {
    let shown = systemctl(&["show", "--property=LoadState,UnitFileState,ActiveState"])?;
    let value = |name: &str| shown.lines().find_map(|line| line.strip_prefix(name).and_then(|rest| rest.strip_prefix('='))).map(str::trim);
    let (Some(load), Some(active)) = (value("LoadState"), value("ActiveState")) else {
        return Err("systemd gave no state".to_owned());
    };
    if !matches!(load, "loaded" | "not-found" | "masked") {
        return Err(format!("unit load state {load}"));
    }
    let enabled = matches!(value("UnitFileState").unwrap_or_default(), "enabled" | "enabled-runtime");
    let failed = active == "failed";
    let loaded = load == "loaded";
    let active = match active {
        "active" | "reloading" => Active::Running,
        "inactive" | "failed" => Active::Stopped,
        other => Active::Transitional(other.to_owned()),
    };
    Ok((enabled, active, failed, loaded))
}

/// One run as `try_restart` reads it.
struct Run {
    load: String,
    active: String,
    invocation: String,
}

/// Restarts the pinned run once, or leaves the unit as it is. A unit that is not loaded and active with `invocation` is
/// not started and not restarted. A repeat reads the new invocation and does not restart again.
///
/// # Errors
///
/// `unit.apply_failed` for a failed read, reset or try-restart, or one that outlasts `budget_ms`. `unit.state_mismatch`
/// when a try-restart does not replace the pinned run, or when a unit that was not that run reads back as started.
fn try_restart(system: &impl System, input: &Input, invocation: &str) -> Result<Ensured, Failure> {
    let limit = Duration::from_millis(input.budget_ms);
    let run = |argv: Vec<String>, code: &'static str| system.run_for(limit, &argv).map_err(|error| Failure::new(code, error));
    let systemctl = |args: &[&str], code: &'static str| {
        let exit = run([strings(&[SYSTEMCTL]), strings(args), strings(&["--", &input.unit])].concat(), code)?;
        match exit.code {
            Some(0) => Ok(String::from_utf8_lossy(&exit.stdout).into_owned()),
            Some(124 | 137) => Err(Failure::new(code, format!("{}: systemctl {} outlasted {} ms", input.unit, args[0], input.budget_ms))),
            _ => Err(Failure::new(code, String::from_utf8_lossy(&exit.stderr).trim().to_owned())),
        }
    };
    let read = |code| run_of(&systemctl, input, code);
    let mut changes = 0;
    let mut before = read("unit.apply_failed")?;
    if input.reset_failed == Some(true) && before.active == "failed" {
        systemctl(&["reset-failed"], "unit.apply_failed")?;
        changes += 1;
        before = read("unit.apply_failed")?;
    }
    let pinned = before.load == "loaded" && before.active == "active" && before.invocation == invocation;
    if pinned {
        // `try-restart` restarts a running unit and does nothing for one that is stopped.
        systemctl(&["try-restart"], "unit.apply_failed")?;
        changes += 1;
    }
    let after = read("unit.read_failed")?;
    let replaced = after.load == "loaded" && after.active == "active" && after.invocation != invocation;
    let unchanged = after.load == before.load && after.active == before.active && after.invocation == before.invocation;
    let was_running = before.load == "loaded" && matches!(before.active.as_str(), "active" | "activating" | "reloading");
    let started = !was_running && after.load == "loaded" && matches!(after.active.as_str(), "active" | "activating" | "reloading");
    if (pinned && !replaced) || (!pinned && (!unchanged || started)) {
        return Err(Failure::new(
            "unit.state_mismatch",
            format!("{}: LoadState={} ActiveState={} InvocationID={}", input.unit, after.load, after.active, after.invocation),
        ));
    }
    Ok(Ensured { changes, report: None })
}

/// `LoadState`, `ActiveState` and `InvocationID` of one unit.
fn run_of(systemctl: &impl Fn(&[&str], &'static str) -> Result<String, Failure>, input: &Input, code: &'static str) -> Result<Run, Failure> {
    let shown = systemctl(&["show", "--property=LoadState", "--property=ActiveState", "--property=InvocationID"], code)?;
    let value = |name: &str| shown.lines().find_map(|line| line.strip_prefix(name).and_then(|rest| rest.strip_prefix('='))).map(|value| value.trim().to_owned());
    match (value("LoadState"), value("ActiveState"), value("InvocationID")) {
        (Some(load), Some(active), Some(invocation)) => Ok(Run { load, active, invocation }),
        _ => Err(Failure::new(code, format!("{}: systemd left a property out", input.unit))),
    }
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
/// The order `reloaded: true` is the desired state. The read is every unit's `NeedDaemonReload`, which is how the manager
/// reports that its configuration is stale. One `yes` runs `systemctl daemon-reload` once. The read after it must be all
/// `no`. A repeat finds `no` and answers 0. The only commands are that show and, when a unit still needs it, `daemon-reload`.
/// It never starts or restarts a service.
///
/// # Errors
///
/// `host.input_invalid` when `reloaded` is not `true` or the budget is outside 1 s to 300 s. `manager.ensure_failed` when a
/// call fails, outlasts the budget, or the show is not `NeedDaemonReload=yes` or `no` for each unit.
/// `manager.state_mismatch` when a unit still needs a reload after the read-back.
pub fn manager_ensure(system: &impl System, input: &serde_json::Value) -> Result<u32, Failure> {
    if input.get("reloaded").is_some_and(serde_json::Value::is_null) || input.get("budget_ms").is_some_and(serde_json::Value::is_null) {
        return Err(invalid("reloaded"));
    }
    let input: ManagerInput = parse(input)?;
    if !input.reloaded || input.budget_ms < MIN_BUDGET_MS || input.budget_ms > MAX_BUDGET_MS {
        return Err(invalid("reloaded"));
    }
    let limit = Duration::from_millis(input.budget_ms);
    let run = |argv: &[&str]| {
        let exit = system.run_for(limit, &strings(argv)).map_err(|error| Failure::new("manager.ensure_failed", error))?;
        match exit.code {
            Some(0) => Ok(String::from_utf8_lossy(&exit.stdout).into_owned()),
            Some(124 | 137) => Err(Failure::new("manager.ensure_failed", format!("systemctl {} outlasted {} ms", argv.get(1).copied().unwrap_or("show"), input.budget_ms))),
            _ => Err(Failure::new("manager.ensure_failed", String::from_utf8_lossy(&exit.stderr).trim().to_owned())),
        }
    };
    let show = || run(&[SYSTEMCTL, "show", "--property=NeedDaemonReload", "--", "*"]);
    let needs = |shown: String| -> Result<bool, Failure> {
        let mut seen = false;
        let mut needs = false;
        for line in shown.lines() {
            match line.trim() {
                "" => {}
                "NeedDaemonReload=yes" => {
                    seen = true;
                    needs = true;
                }
                "NeedDaemonReload=no" => seen = true,
                _ => return Err(Failure::new("manager.ensure_failed", "NeedDaemonReload is missing or not yes or no".to_owned())),
            }
        }
        seen.then_some(needs).ok_or_else(|| Failure::new("manager.ensure_failed", "systemd gave no reload state".to_owned()))
    };
    let mut changes = 0;
    if needs(show()?)? {
        // `daemon-reload` takes no unit. It reloads the manager and does not start a service.
        run(&[SYSTEMCTL, "daemon-reload"])?;
        changes = 1;
    }
    if needs(show()?)? {
        return Err(Failure::new("manager.state_mismatch", "a unit still needs a daemon reload".to_owned()));
    }
    Ok(changes)
}
