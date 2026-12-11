//! `systemd.unit.ensure` with and without `strict`, against a fake systemd that answers both runners. The strict tests hold
//! one row each of the parity with the process family's `process.ensure_state` and `schedule.ensure_timer`.

use std::cell::{Cell, RefCell};
use std::path::Path;
use std::time::Duration;

use crate::{manager_ensure, Changes, Exit, ManagerEnsure, System, UnitEnsure, UnitState};

use super::tests::unit_changes;

/// One unit as `systemctl show` reports it, the verbs that fail, every `systemctl` argv it was given with its time limit, and
/// a clock that each call moves by its cost, up to the call's time limit.
struct Units {
    root: tempfile::TempDir,
    load: RefCell<&'static str>,
    active: RefCell<&'static str>,
    file: RefCell<&'static str>,
    /// An outstanding systemd job, even while the unit still reports `inactive`.
    job: Cell<&'static str>,
    /// What `NextElapseUSecRealtime` answers when it is asked for; `None` leaves it out.
    next_elapse: RefCell<Option<&'static str>>,
    /// Properties a read leaves out, each once more than the given count of reads has run.
    omit: RefCell<Vec<(&'static str, usize)>>,
    /// The state a start leaves the unit in.
    starts_as: Cell<&'static str>,
    /// Verbs whose call fails.
    fail: RefCell<Vec<&'static str>>,
    /// Reads after which every read fails.
    fail_reads_after: Cell<Option<usize>>,
    reads: Cell<usize>,
    /// How long each call takes on the clock, and how long one verb's calls take instead.
    cost: Cell<Duration>,
    costs: RefCell<Vec<(&'static str, Duration)>>,
    calls: RefCell<Vec<Vec<String>>>,
    /// The time limit each strict call was given.
    limits: RefCell<Vec<Duration>>,
    /// How much later than its exit a call's parent wakes, on the clock.
    late: Cell<Duration>,
    /// Properties every read after the first answers instead.
    back: RefCell<Vec<(&'static str, &'static str)>>,
    clock: RefCell<std::time::Instant>,
    /// `NeedDaemonReload` for the manager show, `yes` or `no`.
    need_reload: RefCell<&'static str>,
    /// `daemon-reload` fails, or leaves `NeedDaemonReload` as it was.
    reload_fails: Cell<bool>,
    reload_sticks: Cell<bool>,
    /// `InvocationID` of the one unit. `try-restart` of an active unit replaces it.
    invocation: RefCell<String>,
    /// After this many `InvocationID` reads, the invocation becomes the new value. The read that hits the count still
    /// answers the previous one.
    replace_invocation: Cell<Option<(&'static str, usize)>>,
    /// `reset-failed` exits 0 and leaves `ActiveState=failed`.
    reset_sticks: Cell<bool>,
    /// Unit ids `show '*'` returns, when set. `None` keeps the single unnamed block.
    star: RefCell<Option<Vec<String>>>,
    /// Ids `daemon-reload` adds to [`Self::star`].
    learn: RefCell<Vec<String>>,
    /// Each `show '*'` answer, in order.
    shown: RefCell<Vec<String>>,
}

impl Units {
    fn new(load: &'static str, active: &'static str, file: &'static str) -> Self {
        Self {
            root: tempfile::tempdir().expect("a scratch root"),
            load: RefCell::new(load),
            active: RefCell::new(active),
            file: RefCell::new(file),
            job: Cell::new(""),
            next_elapse: RefCell::default(),
            omit: RefCell::default(),
            starts_as: Cell::new("active"),
            fail: RefCell::default(),
            fail_reads_after: Cell::default(),
            reads: Cell::default(),
            cost: Cell::default(),
            costs: RefCell::default(),
            calls: RefCell::default(),
            limits: RefCell::default(),
            late: Cell::default(),
            back: RefCell::default(),
            clock: RefCell::new(std::time::Instant::now()),
            need_reload: RefCell::new("no"),
            reload_fails: Cell::new(false),
            reload_sticks: Cell::new(false),
            invocation: RefCell::new("before".to_owned()),
            replace_invocation: Cell::new(None),
            reset_sticks: Cell::new(false),
            star: RefCell::new(None),
            learn: RefCell::new(Vec::new()),
            shown: RefCell::new(Vec::new()),
        }
    }

    /// The verbs that change the unit, in order.
    fn changes(&self) -> Vec<String> {
        self.calls
            .borrow()
            .iter()
            .map(|argv| argv[1].clone())
            .filter(|verb| verb != "show")
            .collect()
    }

    fn omitted(&self, property: &str) -> bool {
        self.omit
            .borrow()
            .iter()
            .any(|(name, after)| *name == property && self.reads.get() > *after)
    }

    /// `show '*'` when the test names the units already in memory. `None` keeps the single-unit show.
    fn star_show(&self, argv: &[String]) -> Option<String> {
        if !argv.iter().any(|arg| arg == "*") {
            return None;
        }
        let ids = self.star.borrow().clone()?;
        let need = *self.need_reload.borrow();
        let mut text = String::new();
        for id in ids {
            text.push_str("Id=");
            text.push_str(&id);
            text.push('\n');
            text.push_str("NeedDaemonReload=");
            text.push_str(need);
            text.push_str("\n\n");
        }
        self.shown.borrow_mut().push(text.clone());
        Some(text)
    }

    /// Units `daemon-reload` makes visible to the next `show '*'`.
    fn loaded_units(&self) {
        if let Some(ids) = self.star.borrow_mut().as_mut() {
            for id in self.learn.borrow().iter() {
                if !ids.contains(id) {
                    ids.push(id.clone());
                }
            }
        }
    }

    fn answer(&self, argv: &[String]) -> Result<String, String> {
        self.calls.borrow_mut().push(argv.to_vec());
        if argv[0] != "/usr/bin/systemctl" {
            return Err(format!("not systemctl: {argv:?}"));
        }
        let verb = argv[1].as_str();
        if self.fail.borrow().contains(&verb) {
            return Err(format!("{verb} failed"));
        }
        match verb {
            "show" => {
                self.reads.set(self.reads.get() + 1);
                if self
                    .fail_reads_after
                    .get()
                    .is_some_and(|after| self.reads.get() > after)
                {
                    return Err("Failed to connect to bus".to_owned());
                }
                if let Some(text) = self.star_show(argv) {
                    return Ok(text);
                }
                if argv.iter().any(|arg| arg == "*")
                    && *self.active.borrow() == "inactive"
                    && !argv.iter().any(|arg| arg == "--all")
                {
                    // Without `--all`, `systemctl show -- *` omits loaded inactive units.
                    return Ok("Id=active.service\nNeedDaemonReload=no\n\n".to_owned());
                }
                let active = *self.active.borrow();
                let sub = match active {
                    "active" => "running",
                    "inactive" => "dead",
                    "activating" => "start",
                    other => other,
                };
                // Both argv forms: one `--property=A,B` or one `--property=A` per property.
                let asked = |name: &str| {
                    argv.iter()
                        .filter_map(|arg| arg.strip_prefix("--property="))
                        .any(|list| list.split(',').any(|part| part == name))
                };
                let next = self
                    .next_elapse
                    .borrow()
                    .map(|next| ("NextElapseUSecRealtime", next));
                let properties = [
                    ("LoadState", *self.load.borrow()),
                    ("ActiveState", active),
                    ("SubState", sub),
                    ("UnitFileState", *self.file.borrow()),
                    ("Job", self.job.get()),
                    ("ControlGroup", ""),
                ];
                let back = |(name, value): (&'static str, &'static str)| {
                    let changed = self
                        .back
                        .borrow()
                        .iter()
                        .find(|(changed, _)| *changed == name)
                        .map(|(_, value)| *value);
                    (
                        name,
                        changed.filter(|_| self.reads.get() > 1).unwrap_or(value),
                    )
                };
                let mut text = properties
                    .into_iter()
                    .chain(next)
                    .map(back)
                    .filter(|(name, _)| asked(name) && !self.omitted(name))
                    .map(|(name, value)| [name, "=", value, "\n"].concat())
                    .collect::<String>();
                if asked("InvocationID") && !self.omitted("InvocationID") {
                    text.push_str("InvocationID=");
                    text.push_str(&self.invocation.borrow());
                    text.push('\n');
                    if let Some((next, after)) = self.replace_invocation.get() {
                        if self.reads.get() >= after {
                            *self.invocation.borrow_mut() = next.to_owned();
                        }
                    }
                }
                if asked("NeedDaemonReload") {
                    text.push_str("NeedDaemonReload=");
                    text.push_str(&self.need_reload.borrow());
                    text.push('\n');
                }
                Ok(text)
            }
            "daemon-reload" => {
                if self.reload_fails.get() {
                    return Err("Failed to reload daemon".to_owned());
                }
                if !self.reload_sticks.get() {
                    *self.need_reload.borrow_mut() = "no";
                }
                self.loaded_units();
                Ok(String::new())
            }
            "reset-failed" => {
                if *self.active.borrow() == "failed" && !self.reset_sticks.get() {
                    *self.active.borrow_mut() = "inactive";
                }
                Ok(String::new())
            }
            "try-restart" => {
                // A running unit gets a new run. A stopped unit is left stopped.
                if *self.active.borrow() == "active" {
                    *self.invocation.borrow_mut() = "after".to_owned();
                }
                Ok(String::new())
            }
            "enable" => {
                *self.file.borrow_mut() = "enabled";
                Ok(String::new())
            }
            "disable" => {
                *self.file.borrow_mut() = "disabled";
                Ok(String::new())
            }
            "start" => {
                *self.active.borrow_mut() = self.starts_as.get();
                Ok(String::new())
            }
            // systemd keeps a failed unit failed through a stop.
            "stop" => {
                if !argv.iter().any(|arg| arg == "--no-block") {
                    self.job.set("");
                }
                if *self.active.borrow() != "failed" {
                    *self.active.borrow_mut() = "inactive";
                }
                Ok(String::new())
            }
            other => Err(format!("unexpected verb {other}")),
        }
    }
}

impl System for Units {
    fn root(&self) -> &Path {
        self.root.path()
    }

    fn run(&self, _seconds: u32, argv: &[String]) -> Result<String, String> {
        self.answer(argv)
    }

    fn change(&self, _seconds: u32, _argv: &[String]) -> Result<String, String> {
        Err("the changing runner".to_owned())
    }

    fn run_clean(&self, _limit: Duration, _argv: &[String]) -> Result<String, String> {
        Err("the clean runner".to_owned())
    }

    /// As `timeout`: exit 124 when the call's cost outlasts its limit, else the answer's exit; the parent wakes `late` after.
    fn run_for(&self, limit: Duration, argv: &[String]) -> Result<Exit, String> {
        // `daemon-reload` is the manager's command: it takes no unit.
        let manager_reload = argv.len() == 2 && argv[1] == "daemon-reload";
        if !manager_reload && argv.iter().position(|arg| arg == "--") != Some(argv.len() - 2) {
            return Err(format!(
                "the unit is not the one operand after --: {argv:?}"
            ));
        }
        self.limits.borrow_mut().push(limit);
        let cost = self
            .costs
            .borrow()
            .iter()
            .find(|(verb, _)| *verb == argv[1])
            .map_or(self.cost.get(), |(_, cost)| *cost);
        *self.clock.borrow_mut() += cost.min(limit) + self.late.get();
        if cost > limit {
            self.calls.borrow_mut().push(argv.to_vec());
            return Ok(Exit {
                code: Some(124),
                stdout: Vec::new(),
                stderr: Vec::new(),
            });
        }
        Ok(match self.answer(argv) {
            Ok(stdout) => Exit {
                code: Some(0),
                stdout: stdout.into_bytes(),
                stderr: Vec::new(),
            },
            Err(stderr) => Exit {
                code: Some(1),
                stdout: Vec::new(),
                stderr: stderr.into_bytes(),
            },
        })
    }

    fn now(&self) -> std::time::Instant {
        *self.clock.borrow()
    }

    fn sleep(&self, duration: Duration) {
        *self.clock.borrow_mut() += duration;
    }
}

#[test]
fn unit_ensure_cancels_queued_boot_start_before_removal() {
    let units = Units::new("loaded", "inactive", "enabled");
    units.job.set("42");

    assert_eq!(
        unit_changes(
            &units,
            &UnitEnsure {
                unit: "orbit-proxy.service".into(),
                enabled: false,
                state: UnitState::Stopped,
                budget_ms: 1000,
            },
        ),
        Ok(2)
    );
    assert_eq!(units.job.get(), "", "the boot job must be gone");
    assert_eq!(units.changes(), ["disable", "stop"]);
}

#[test]
fn unit_ensure_stops_an_activating_service_within_the_remaining_budget() {
    let units = Units::new("loaded", "activating", "enabled");
    units.cost.set(Duration::from_millis(100));
    units
        .costs
        .borrow_mut()
        .push(("stop", Duration::from_millis(801)));
    let input = UnitEnsure {
        unit: "orbit-proxy.service".into(),
        enabled: false,
        state: UnitState::Stopped,
        budget_ms: 1000,
    };

    let error = unit_changes(&units, &input).expect_err("stop outlasts the remaining 800 ms");
    assert_eq!(error.code, "unit.ensure_failed");
    assert_eq!(units.changes(), ["disable", "stop"]);
    assert_eq!(units.limits.borrow()[2], Duration::from_millis(800));
    assert_eq!(units.reads.get(), 1);

    units.costs.borrow_mut().clear();
    assert_eq!(unit_changes(&units, &input), Ok(1));
    assert_eq!(*units.active.borrow(), "inactive");
}

#[test]
fn unit_ensure_rejects_a_stopped_service_with_remaining_processes() {
    let units = Units::new("loaded", "active", "disabled");
    units
        .back
        .borrow_mut()
        .push(("ControlGroup", "/system.slice/orbit-proxy.service"));

    let error = unit_changes(
        &units,
        &UnitEnsure {
            unit: "orbit-proxy.service".into(),
            enabled: false,
            state: UnitState::Stopped,
            budget_ms: 1000,
        },
    )
    .expect_err("systemd still has a cgroup after stopping");
    assert_eq!(error.code, "unit.ensure_failed");
    assert_eq!(units.changes(), ["stop"]);
    assert_eq!(units.reads.get(), 2);
}

#[test]
fn unit_ensure_keeps_its_argv_and_answer() {
    let units = Units::new("loaded", "inactive", "disabled");
    assert_eq!(
        unit_changes(
            &units,
            &UnitEnsure {
                unit: "web.service".into(),
                enabled: true,
                state: UnitState::Running,
                budget_ms: 1000
            }
        ),
        Ok(2)
    );
    let calls: Vec<Vec<String>> = units.calls.borrow().clone();
    let expected: Vec<Vec<&str>> = vec![
        vec![
            "/usr/bin/systemctl",
            "show",
            "--property=LoadState,UnitFileState,ActiveState,Job,ControlGroup",
            "--",
            "web.service",
        ],
        vec!["/usr/bin/systemctl", "enable", "--", "web.service"],
        vec!["/usr/bin/systemctl", "start", "--", "web.service"],
        vec![
            "/usr/bin/systemctl",
            "show",
            "--property=LoadState,UnitFileState,ActiveState,Job,ControlGroup",
            "--",
            "web.service",
        ],
    ];
    assert_eq!(calls, expected);
}

/// Verbs that would start or restart a service.
fn starts(units: &Units) -> Vec<String> {
    let banned = [
        "start",
        "restart",
        "reload",
        "try-restart",
        "reload-or-restart",
        "try-reload-or-restart",
    ];
    units
        .calls
        .borrow()
        .iter()
        .map(|argv| argv[1].clone())
        .filter(|verb| banned.contains(&verb.as_str()))
        .collect()
}

#[test]
fn the_manager_reloads_once_and_a_repeat_does_not() {
    let units = Units::new("loaded", "active", "enabled");
    *units.need_reload.borrow_mut() = "yes";
    let input = ManagerEnsure { budget_ms: 5000 };
    assert_eq!(manager_ensure(&units, &input), Ok(Changes { count: 1 }));
    assert_eq!(units.changes(), ["daemon-reload"]);
    assert_eq!(starts(&units), Vec::<String>::new());
    // The manager has loaded its unit files. A repeat answers 0 and does not reload again.
    assert_eq!(manager_ensure(&units, &input), Ok(Changes { count: 0 }));
    assert_eq!(units.changes(), ["daemon-reload"]);
    assert_eq!(starts(&units), Vec::<String>::new());
    // Already loaded: nothing to reload, and still no service is started.
    let units = Units::new("loaded", "inactive", "disabled");
    assert_eq!(manager_ensure(&units, &input), Ok(Changes { count: 0 }));
    assert_eq!(units.changes(), Vec::<String>::new());
    assert_eq!(starts(&units), Vec::<String>::new());
}

#[test]
fn the_manager_includes_inactive_loaded_units_when_checking_reload_state() {
    let units = Units::new("loaded", "inactive", "enabled");
    *units.need_reload.borrow_mut() = "yes";
    let input = ManagerEnsure { budget_ms: 5000 };
    assert_eq!(manager_ensure(&units, &input), Ok(Changes { count: 1 }));
    assert_eq!(units.changes(), ["daemon-reload"]);
    assert_eq!(starts(&units), Vec::<String>::new());
    let show_calls: Vec<Vec<String>> = units
        .calls
        .borrow()
        .iter()
        .filter(|argv| argv.get(1).map(String::as_str) == Some("show"))
        .cloned()
        .collect();
    assert_eq!(show_calls.len(), 2);
    for argv in &show_calls {
        assert!(
            argv.iter().any(|arg| arg == "--all"),
            "missing --all: {argv:?}"
        );
    }
}

#[test]
fn the_manager_refuses_a_reload_that_does_not_converge_and_a_bad_order() {
    let units = Units::new("loaded", "active", "enabled");
    *units.need_reload.borrow_mut() = "yes";
    units.reload_sticks.set(true);
    assert_eq!(
        manager_ensure(&units, &ManagerEnsure { budget_ms: 5000 })
            .expect_err("still needed")
            .code,
        "manager.state_mismatch"
    );
    assert_eq!(units.changes(), ["daemon-reload"]);
    for budget_ms in [999, 300_001] {
        let input = ManagerEnsure { budget_ms };
        let units = Units::new("loaded", "active", "enabled");
        assert_eq!(
            manager_ensure(&units, &input).expect_err("refused").code,
            "host.input_invalid",
            "{input:?}"
        );
        assert_eq!(units.calls.borrow().len(), 0, "{input:?}");
    }
}
