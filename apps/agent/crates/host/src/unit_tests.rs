//! `systemd.unit.ensure` with and without `strict`, against a fake systemd that answers both runners.

use std::cell::{Cell, RefCell};
use std::path::Path;
use std::time::Duration;

use serde_json::{json, Value};

use crate::{unit_ensure, unit_ensure_answer, System};

/// One unit as `systemctl show` reports it, the verbs that fail, every `systemctl` argv it was given, and a clock that each
/// call moves by its cost, up to the call's time limit.
struct Units {
    root: tempfile::TempDir,
    load: RefCell<&'static str>,
    active: RefCell<&'static str>,
    file: RefCell<&'static str>,
    /// What `NextElapseUSecRealtime` answers when it is asked for; `None` leaves it out.
    next_elapse: RefCell<Option<&'static str>>,
    /// Whether a read leaves `UnitFileState` out.
    omit_file: Cell<bool>,
    /// The state a start leaves the unit in.
    starts_as: Cell<&'static str>,
    /// Verbs whose call fails.
    fail: RefCell<Vec<&'static str>>,
    /// Reads after which every read fails, or leaves `NextElapseUSecRealtime` out.
    fail_reads_after: Cell<Option<usize>>,
    omit_next_after: Cell<Option<usize>>,
    reads: Cell<usize>,
    /// How long each call takes on the clock.
    cost: Cell<Duration>,
    calls: RefCell<Vec<Vec<String>>>,
    clock: RefCell<std::time::Instant>,
}

impl Units {
    fn new(load: &'static str, active: &'static str, file: &'static str) -> Self {
        Self {
            root: tempfile::tempdir().expect("a scratch root"),
            load: RefCell::new(load),
            active: RefCell::new(active),
            file: RefCell::new(file),
            next_elapse: RefCell::default(),
            omit_file: Cell::default(),
            starts_as: Cell::new("active"),
            fail: RefCell::default(),
            fail_reads_after: Cell::default(),
            omit_next_after: Cell::default(),
            reads: Cell::default(),
            cost: Cell::default(),
            calls: RefCell::default(),
            clock: RefCell::new(std::time::Instant::now()),
        }
    }

    /// The verbs that change the unit, in order.
    fn changes(&self) -> Vec<String> {
        self.calls.borrow().iter().map(|argv| argv[1].clone()).filter(|verb| verb != "show").collect()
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
                if self.fail_reads_after.get().is_some_and(|after| self.reads.get() > after) {
                    return Err("Failed to connect to bus".to_owned());
                }
                let mut shown = format!("LoadState={}\nActiveState={}\n", self.load.borrow(), self.active.borrow());
                if !self.omit_file.get() {
                    shown = format!("{shown}UnitFileState={}\n", self.file.borrow());
                }
                let omit = self.omit_next_after.get().is_some_and(|after| self.reads.get() > after);
                if let Some(next) = self.next_elapse.borrow().filter(|_| !omit && argv[2].contains("NextElapseUSecRealtime")) {
                    shown = format!("{shown}NextElapseUSecRealtime={next}\n");
                }
                Ok(shown)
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

    fn status(&self, _seconds: u32, _argv: &[String]) -> Result<(Option<i32>, Vec<u8>), String> {
        Err("no status".to_owned())
    }

    fn run_clean(&self, limit: Duration, argv: &[String]) -> Result<String, String> {
        if argv.iter().position(|arg| arg == "--") != Some(argv.len() - 2) {
            return Err(format!("the unit is not the one operand after --: {argv:?}"));
        }
        let cost = self.cost.get();
        *self.clock.borrow_mut() += cost.min(limit);
        if cost > limit {
            return Err("timeout ended the call".to_owned());
        }
        self.answer(argv)
    }

    fn blob(&self, _sha256: &str) -> Result<Vec<u8>, String> {
        Err("no blobs".to_owned())
    }

    fn now(&self) -> std::time::Instant {
        *self.clock.borrow()
    }

    fn sleep(&self, duration: Duration) {
        *self.clock.borrow_mut() += duration;
    }
}

fn strict(fields: &Value) -> Value {
    let mut input = json!({"unit": "web.service", "enabled": true, "budget_ms": 1000, "strict": true});
    input.as_object_mut().expect("object").extend(fields.as_object().expect("object").clone());
    input
}

fn code(units: &Units, input: &Value) -> &'static str {
    unit_ensure(units, input).expect_err("a failure").code
}

fn report(units: &Units, input: &Value) -> Value {
    serde_json::from_str(&unit_ensure_answer(units, input).expect("an answer").report.expect("a report")).expect("json")
}

#[test]
fn strict_refuses_a_unit_that_is_not_loaded_before_any_change() {
    for load in ["not-found", "masked"] {
        let units = Units::new(load, "inactive", "");
        assert_eq!(code(&units, &strict(&json!({"state": "stopped"}))), "unit.missing");
        assert_eq!(units.changes(), Vec::<String>::new(), "no systemctl verb runs for a {load} unit");
        // The load state decides before any other property is demanded.
        let units = Units::new(load, "inactive", "");
        units.omit_file.set(true);
        assert_eq!(code(&units, &strict(&json!({"state": "stopped"}))), "unit.missing");
    }
    // Without strict, a stop of a unit systemd does not know stays a stopped unit.
    let units = Units::new("not-found", "inactive", "");
    assert_eq!(unit_ensure(&units, &json!({"unit": "web.service", "enabled": false, "state": "stopped", "budget_ms": 1000})), Ok(0));
}

#[test]
fn strict_answers_one_code_per_phase() {
    let units = Units::new("loaded", "inactive", "disabled");
    units.fail_reads_after.set(Some(0));
    assert_eq!(code(&units, &strict(&json!({"state": "running"}))), "unit.apply_failed", "the first read");
    for verb in ["enable", "start"] {
        let units = Units::new("loaded", "inactive", "disabled");
        units.fail.borrow_mut().push(verb);
        assert_eq!(code(&units, &strict(&json!({"state": "running"}))), "unit.apply_failed", "{verb}");
    }
    let units = Units::new("loaded", "active", "enabled");
    units.fail.borrow_mut().push("stop");
    assert_eq!(code(&units, &strict(&json!({"state": "stopped"}))), "unit.apply_failed", "a failed stop job");
    let units = Units::new("loaded", "activating", "enabled");
    assert_eq!(code(&units, &strict(&json!({"state": "running"}))), "unit.apply_failed", "still activating after the budget");
    let units = Units::new("loaded", "inactive", "enabled");
    units.fail.borrow_mut().push("stop");
    assert_eq!(code(&units, &strict(&json!({"state": "stopped", "final_stop": true}))), "unit.stop_failed");
    let units = Units::new("loaded", "inactive", "disabled");
    units.fail_reads_after.set(Some(1));
    assert_eq!(code(&units, &strict(&json!({"state": "running"}))), "unit.read_failed");
    let units = Units::new("loaded", "inactive", "disabled");
    units.omit_file.set(true);
    assert_eq!(code(&units, &strict(&json!({"state": "running"}))), "unit.apply_failed", "a first read without UnitFileState");
    let units = Units::new("loaded", "active", "enabled");
    units.fail.borrow_mut().push("disable");
    assert_eq!(code(&units, &strict(&json!({"enabled": false}))), "unit.apply_failed", "disable");
    let units = Units::new("loaded", "failed", "enabled");
    assert_eq!(code(&units, &strict(&json!({"state": "stopped"}))), "unit.state_mismatch");
    // Without strict every phase stays `unit.ensure_failed`.
    let units = Units::new("loaded", "inactive", "disabled");
    units.fail.borrow_mut().push("start");
    assert_eq!(code(&units, &json!({"unit": "web.service", "enabled": false, "state": "running", "budget_ms": 1000})), "unit.ensure_failed");
}

#[test]
fn strict_waits_for_each_job_and_the_final_stop_follows_it() {
    let units = Units::new("loaded", "active", "enabled");
    assert_eq!(unit_ensure(&units, &strict(&json!({"state": "stopped", "final_stop": true}))), Ok(1));
    let verbs: Vec<Vec<String>> = units.calls.borrow().iter().filter(|argv| argv[1] != "show").cloned().collect();
    assert_eq!(verbs, [vec!["/usr/bin/systemctl", "stop", "--", "web.service"], vec!["/usr/bin/systemctl", "stop", "--no-block", "--", "web.service"]], "a blocking stop job, then the queued final stop");
    let units = Units::new("loaded", "inactive", "disabled");
    assert_eq!(unit_ensure(&units, &strict(&json!({"state": "running"}))), Ok(2));
    let start = units.calls.borrow().iter().find(|argv| argv[1] == "start").cloned().expect("a start");
    assert_eq!(start, ["/usr/bin/systemctl", "start", "--", "web.service"]);
    // A job that outlasts the budget is the change's failure.
    let units = Units::new("loaded", "inactive", "enabled");
    units.cost.set(Duration::from_millis(600));
    assert_eq!(code(&units, &strict(&json!({"state": "running"}))), "unit.apply_failed");
}

#[test]
fn strict_counts_a_transition_the_budget_ends_in_as_the_change_failing() {
    // The deadline falls in the wait: no cost per call, so the polls sleep out the budget.
    let units = Units::new("loaded", "inactive", "enabled");
    units.starts_as.set("reloading");
    assert_eq!(code(&units, &strict(&json!({"state": "running"}))), "unit.apply_failed");
    // The deadline falls in the next read: reads at 0, 400 and 850 ms, the last cut off at 1000 ms.
    let units = Units::new("loaded", "inactive", "enabled");
    units.starts_as.set("reloading");
    units.cost.set(Duration::from_millis(200));
    assert_eq!(code(&units, &strict(&json!({"state": "running"}))), "unit.apply_failed");
    assert_eq!(units.reads.get(), 2, "the third read was cut off by the deadline");
}

#[test]
fn strict_requires_the_exact_states() {
    // A failed unit is not stopped: the stop runs, and the read-back still differs.
    let units = Units::new("loaded", "failed", "enabled");
    assert_eq!(code(&units, &strict(&json!({"state": "stopped"}))), "unit.state_mismatch");
    assert_eq!(units.changes(), ["stop"]);
    // `enabled-runtime` is not `enabled`.
    let units = Units::new("loaded", "inactive", "enabled-runtime");
    assert_eq!(unit_ensure(&units, &strict(&json!({"state": "running"}))), Ok(2));
    assert_eq!(units.changes(), ["enable", "start"]);
    // Without strict, a failed unit counts as stopped and nothing runs.
    let units = Units::new("loaded", "failed", "enabled");
    assert_eq!(unit_ensure(&units, &json!({"unit": "web.service", "enabled": true, "state": "stopped", "budget_ms": 1000})), Ok(0));
    assert_eq!(units.changes(), Vec::<String>::new());
    let units = Units::new("loaded", "inactive", "enabled-runtime");
    assert_eq!(unit_ensure(&units, &json!({"unit": "web.service", "enabled": true, "state": "running", "budget_ms": 1000})), Ok(1));
    assert_eq!(units.changes(), ["start"]);
}

#[test]
fn strict_final_stop_stops_once_more_and_counts_no_change() {
    let units = Units::new("loaded", "inactive", "enabled");
    assert_eq!(unit_ensure(&units, &strict(&json!({"state": "stopped", "final_stop": true}))), Ok(0));
    assert_eq!(units.changes(), ["stop"]);
}

#[test]
fn strict_refuses_fields_outside_their_shape_before_any_call() {
    for input in [
        strict(&json!({"state": "running", "final_stop": true})),
        strict(&json!({"state": "running", "final_stop": false})),
        strict(&json!({"final_stop": true})),
        strict(&json!({"final_stop": false})),
        strict(&json!({"state": null})),
        strict(&json!({"state": "running", "report": null})),
        strict(&json!({"state": "stopped", "final_stop": null})),
        strict(&json!({"state": "stopped", "other": 1})),
        json!({"unit": "web.service", "enabled": true, "state": "stopped", "budget_ms": 1000, "final_stop": true}),
        json!({"unit": "web.service", "enabled": true, "state": "stopped", "budget_ms": 1000, "report": true}),
        json!({"unit": "web.service", "enabled": true, "state": "stopped", "budget_ms": 1000, "final_stop": false}),
        json!({"unit": "web.service", "enabled": true, "state": "stopped", "budget_ms": 1000, "report": null}),
        json!({"unit": "web.service", "enabled": true, "state": "stopped", "budget_ms": 1000, "final_stop": null}),
        json!({"unit": "web.service", "enabled": true, "state": null, "budget_ms": 1000}),
        json!({"unit": "web.service", "enabled": true, "budget_ms": 1000}),
        // The positional form keeps base's four fields: no new field, and no null, comes in by position.
        json!(["web.service", false, "running", 2000, true, null, null]),
        json!(["web.service", false, "running", 2000, true]),
        json!(["web.service", true, "stopped", 2000, false, null, null]),
        json!(["web.service", true, "stopped", 2000, false]),
        json!(["web.service", true, null, 2000]),
    ] {
        let units = Units::new("loaded", "inactive", "enabled");
        assert_eq!(code(&units, &input), "host.input_invalid", "{input}");
        assert_eq!(units.calls.borrow().len(), 0);
    }
}

#[test]
fn the_positional_form_keeps_its_four_fields() {
    let units = Units::new("loaded", "inactive", "disabled");
    assert_eq!(unit_ensure(&units, &json!(["web.service", true, "running", 1000])), Ok(2));
}

#[test]
fn strict_report_answers_the_read_back() {
    let units = Units::new("loaded", "inactive", "disabled");
    *units.next_elapse.borrow_mut() = Some("Sat 2026-11-28 17:00:00 UTC");
    let input = json!({"unit": "nightly.timer", "enabled": true, "state": "running", "budget_ms": 1000, "strict": true, "report": true});
    assert_eq!(report(&units, &input), json!({"changes": 2, "load_state": "loaded", "active_state": "active", "unit_file_state": "enabled", "next_elapse": "Sat 2026-11-28 17:00:00 UTC"}));
    // An empty next elapse is answered empty.
    *units.next_elapse.borrow_mut() = Some("");
    assert_eq!(report(&units, &input), json!({"changes": 0, "load_state": "loaded", "active_state": "active", "unit_file_state": "enabled", "next_elapse": ""}));
    // With report, the read-back must answer the next elapse.
    let units = Units::new("loaded", "inactive", "disabled");
    *units.next_elapse.borrow_mut() = Some("");
    units.omit_next_after.set(Some(1));
    assert_eq!(code(&units, &input), "unit.read_failed");
    // Without report it is neither asked for nor required, for a timer too, and the answer stays the count.
    let units = Units::new("loaded", "active", "enabled");
    let input = json!({"unit": "nightly.timer", "enabled": true, "state": "running", "budget_ms": 1000, "strict": true});
    assert_eq!(unit_ensure_answer(&units, &input).map(|ensured| (ensured.changes, ensured.report)), Ok((0, None)));
    assert!(units.calls.borrow().iter().all(|argv| argv[2] == "--property=LoadState,ActiveState,UnitFileState"), "{:?}", units.calls.borrow());
}

#[test]
fn strict_without_a_state_converges_the_boot_policy_alone() {
    // `report` is for timers, which answer their next elapse.
    let units = Units::new("loaded", "active", "enabled");
    *units.next_elapse.borrow_mut() = Some("");
    assert_eq!(report(&units, &strict(&json!({"unit": "nightly.timer", "enabled": false, "report": true}))), json!({"changes": 1, "load_state": "loaded", "active_state": "active", "unit_file_state": "disabled", "next_elapse": ""}));
    assert_eq!(units.changes(), ["disable"]);
    // An activating unit is enabled at once: its activity is reported as found and never waited for.
    let units = Units::new("loaded", "activating", "disabled");
    *units.next_elapse.borrow_mut() = Some("");
    let before = units.now();
    assert_eq!(report(&units, &strict(&json!({"unit": "nightly.timer", "enabled": true, "report": true}))), json!({"changes": 1, "load_state": "loaded", "active_state": "activating", "unit_file_state": "enabled", "next_elapse": ""}));
    assert_eq!((units.changes(), units.reads.get(), units.now()), (vec!["enable".to_owned()], 2, before));
    // A service, without report: only the boot policy is checked.
    let units = Units::new("loaded", "activating", "disabled");
    assert_eq!(unit_ensure(&units, &strict(&json!({"enabled": true}))), Ok(1));
    assert_eq!(units.changes(), ["enable"]);
}

#[test]
fn non_strict_keeps_its_argv_and_answer() {
    let units = Units::new("loaded", "inactive", "disabled");
    assert_eq!(unit_ensure_answer(&units, &json!({"unit": "web.service", "enabled": true, "state": "running", "budget_ms": 1000})).map(|ensured| (ensured.changes, ensured.report)), Ok((2, None)));
    let calls: Vec<Vec<String>> = units.calls.borrow().clone();
    let expected: Vec<Vec<&str>> = vec![
        vec!["/usr/bin/systemctl", "show", "--property=LoadState,UnitFileState,ActiveState", "web.service"],
        vec!["/usr/bin/systemctl", "enable", "web.service"],
        vec!["/usr/bin/systemctl", "start", "--no-block", "web.service"],
        vec!["/usr/bin/systemctl", "show", "--property=LoadState,UnitFileState,ActiveState", "web.service"],
    ];
    assert_eq!(calls, expected);
}
