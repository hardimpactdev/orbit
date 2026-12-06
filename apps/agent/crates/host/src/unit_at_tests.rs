//! `systemd.unit.read` and `systemd.unit.restart` with `at`, and `systemd.unit.restart` with `reset_failed`, against a guest
//! that answers `incus query` with its state and `incus exec` with the systemd inside it, and the same systemd on the Node.
//! Every call is kept as it ran, so each test compares the exact argv list.

use std::cell::RefCell;
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::{manager_ensure, strings, unit_read, unit_restart, unit_signal, Attempt, Exit, Failure, System};

const UNIT: &str = "tunnel.service";
const SYSTEMCTL: &str = "/usr/bin/systemctl";
const QUERY: &str = "/1.0/instances/copy-1/state?project=copies";
const LOCAL_QUERY: &str = "local:/1.0/instances/copy-1/state?project=copies";
const RESTART_SHOW: &[&str] = &[
    "show",
    "--property=LoadState,ActiveState,InvocationID,ActiveEnterTimestampMonotonic,MainPID",
];
const READ_SHOW: &[&str] = &[
    "show",
    "--property=LoadState",
    "--property=ActiveState",
    "--property=SubState",
    "--property=UnitFileState",
    "--property=NextElapseUSecRealtime",
];
const RUNTIME_SHOW: &[&str] = &[
    "show",
    "--property=LoadState,ActiveState,SubState,UnitFileState,MainPID,ControlPID,ControlGroup,Job",
];
const ID: &[&str] = &["show", "--property=InvocationID", "--value"];

/// One Incus instance with one unit, and the Node's own systemd with the same unit.
struct Guest {
    root: tempfile::TempDir,
    /// What `incus query` answers as the instance's `status`; `None` answers no instance.
    status: RefCell<Option<&'static str>>,
    active: RefCell<&'static str>,
    invocation: RefCell<u32>,
    entered: RefCell<u64>,
    /// Whether `reset-failed` fails.
    reset_fails: bool,
    /// Every call as it ran, with its limit.
    calls: RefCell<Vec<(Duration, Vec<String>)>>,
    /// The test's clock: each call moves it by its verb's cost, and each read of it by `tick`.
    clock: RefCell<Instant>,
    /// How long a call takes, by `query`, `show`, `reset-failed` or `restart`.
    costs: RefCell<Vec<(&'static str, Duration)>>,
    tick: Duration,
    /// What `incus query` answers instead of the state, byte for byte.
    body: RefCell<Option<&'static str>>,
    /// Whether `incus query` cannot start.
    unlaunchable: bool,
}

impl Guest {
    fn new() -> Self {
        Self {
            root: tempfile::tempdir().expect("a scratch root"),
            status: RefCell::new(Some("Running")),
            active: RefCell::new("active"),
            invocation: RefCell::new(1),
            entered: RefCell::new(100),
            reset_fails: false,
            calls: RefCell::default(),
            clock: RefCell::new(Instant::now()),
            costs: RefCell::default(),
            tick: Duration::ZERO,
            body: RefCell::default(),
            unlaunchable: false,
        }
    }

    fn argvs(&self) -> Vec<Vec<String>> {
        self.calls
            .borrow()
            .iter()
            .map(|(_, argv)| argv.clone())
            .collect()
    }

    /// Answers one call: `incus query` of the state, `systemctl` inside the instance through `incus exec`, or on the Node.
    #[expect(
        clippy::too_many_lines,
        reason = "Keep validation, execution, and settlement of this primitive together"
    )]
    fn answer(&self, limit: Duration, argv: &[String]) -> Exit {
        self.calls.borrow_mut().push((limit, argv.to_vec()));
        let verb = if argv.get(1).map(String::as_str) == Some("query") {
            "query"
        } else {
            ["reset-failed", "restart", "show", "kill"]
                .into_iter()
                .find(|verb| argv.iter().any(|part| part == verb))
                .unwrap_or_default()
        };
        let cost = self
            .costs
            .borrow()
            .iter()
            .find(|(named, _)| *named == verb)
            .map_or(Duration::ZERO, |(_, cost)| *cost);
        *self.clock.borrow_mut() += cost;
        let done = |stdout: String| Exit {
            code: Some(0),
            stdout: stdout.into_bytes(),
            stderr: Vec::new(),
        };
        let error = |code: i32, message: &str| Exit {
            code: Some(code),
            stdout: Vec::new(),
            stderr: message.as_bytes().to_vec(),
        };
        if argv == strings(&["/usr/bin/incus", "query", QUERY])
            || argv == strings(&["/usr/bin/incus", "query", LOCAL_QUERY])
        {
            if let Some(body) = *self.body.borrow() {
                return done(body.to_owned());
            }
            return match *self.status.borrow() {
                Some(status) => done(json!({"status": status, "status_code": 103}).to_string()),
                None => error(1, "Error: Failed to fetch instance \"copy-1\" in project \"copies\": Instance not found"),
            };
        }
        let mut prefix = strings(&[
            "/usr/bin/incus",
            "--project",
            "copies",
            "exec",
            "--disable-stdin",
            "copy-1",
            "--",
            "/usr/bin/env",
            "-i",
            "/usr/bin/timeout",
        ]);
        if argv.get(5).is_some_and(|target| target == "local:copy-1") {
            prefix[5] = "local:copy-1".into();
        }
        let inner = if argv.starts_with(&prefix) {
            if argv.get(prefix.len()) != Some(&crate::at::seconds(limit)) {
                return error(2, "the bound inside is not the call's limit");
            }
            if *self.status.borrow() != Some("Running") {
                return error(1, "Error: Instance is not running");
            }
            &argv[prefix.len() + 1..]
        } else {
            argv
        };
        if inner == strings(&[SYSTEMCTL, "daemon-reload"]) {
            return done(String::new());
        }
        if inner.first().map(String::as_str) != Some(SYSTEMCTL)
            || inner.get(inner.len().saturating_sub(2)..) != Some(&strings(&["--", UNIT])[..])
        {
            return error(2, "not a fixed systemctl argv with the unit after --");
        }
        let verbs: Vec<&str> = inner[1..inner.len() - 2]
            .iter()
            .map(String::as_str)
            .collect();
        let invocation = format!("{:032x}", *self.invocation.borrow());
        match verbs.as_slice() {
            ["show", "--property=LoadState,ActiveState,NRestarts"] => done(format!(
                "LoadState=loaded\nActiveState={}\nNRestarts={}\n", self.active.borrow(), self.invocation.borrow()
            )),
            ["show", "--property=ActiveState,SubState,Result,ExecMainStatus,NRestarts"] => done(
                "ActiveState=failed\nSubState=failed\nResult=exit-code\nExecMainStatus=42\nNRestarts=3\n".to_owned()
            ),
            shown if shown == RESTART_SHOW => done(format!(
                "LoadState=loaded\nActiveState={}\nInvocationID={invocation}\nActiveEnterTimestampMonotonic={}\nMainPID=42\n",
                self.active.borrow(),
                self.entered.borrow()
            )),
            shown if shown == READ_SHOW => done(format!("LoadState=loaded\nActiveState={}\nSubState=running\nUnitFileState=enabled\nNextElapseUSecRealtime=\n", self.active.borrow())),
            shown if shown == RUNTIME_SHOW => done(format!(
                "LoadState=loaded\nActiveState={}\nSubState=running\nUnitFileState=enabled\nMainPID=42\nControlPID=0\nControlGroup=/system.slice/{UNIT}\nJob=87\n",
                self.active.borrow(),
            )),
            shown if shown == ID => done(format!("{invocation}\n")),
            ["reset-failed"] if self.reset_fails => error(1, "Failed to reset failed state"),
            ["reset-failed"] => {
                *self.active.borrow_mut() = "inactive";
                done(String::new())
            }
            ["kill", "--kill-who=main", "--signal=SIGHUP"] => done(String::new()),
            ["restart", "--no-block"] => {
                *self.invocation.borrow_mut() += 1;
                *self.entered.borrow_mut() += 1000;
                *self.active.borrow_mut() = "active";
                done(String::new())
            }
            _ => error(2, "an unexpected verb"),
        }
    }
}

#[test]
fn forced_manager_reload_targets_only_the_running_guest() {
    let system = Guest::new();
    let input = json!({"reloaded": true, "force": true, "budget_ms": 5000,
        "at": {"instance": {"project": "copies", "name": "copy-1"}}});
    assert_eq!(manager_ensure(&system, &input), Ok(1));
    assert_eq!(
        system.argvs(),
        [
            strings(&["/usr/bin/incus", "query", QUERY]),
            strings(&["/usr/bin/incus", "--project", "copies", "exec", "--disable-stdin", "local:copy-1",
                "--", "/usr/bin/env", "-i", "/usr/bin/timeout", &crate::at::seconds(Duration::from_secs(5)),
                SYSTEMCTL, "daemon-reload"]),
        ]
    );
}

#[test]
fn manager_refuses_a_stopped_guest_or_an_implicit_guest_reload() {
    let system = Guest::new();
    *system.status.borrow_mut() = Some("Stopped");
    let mut input = json!({"reloaded": true, "force": true, "budget_ms": 5000,
        "at": {"instance": {"project": "copies", "name": "copy-1"}}});
    assert_eq!(manager_ensure(&system, &input).unwrap_err().code, "manager.ensure_failed");
    assert_eq!(system.argvs(), [strings(&["/usr/bin/incus", "query", QUERY])]);
    system.calls.borrow_mut().clear();
    input.as_object_mut().unwrap().remove("force");
    assert_eq!(manager_ensure(&system, &input).unwrap_err().code, "host.input_invalid");
    assert_eq!(system.argvs(), Vec::<Vec<String>>::new());
}

#[test]
fn unit_diagnostics_reads_the_five_properties_only_in_the_guest() {
    let system = Guest::new();
    let mut input = json!({"unit": UNIT, "budget_ms": 5000, "diagnostics": true,
        "at": {"instance": {"project": "copies", "name": "copy-1"}}});
    let answer: Value = serde_json::from_str(&unit_read(&system, &input).unwrap()).unwrap();
    assert_eq!(answer, json!({"active_state":"failed","sub_state":"failed","result":"exit-code",
        "exec_main_status":42,"n_restarts":3}));
    assert_eq!(system.argvs().len(), 2);
    assert!(system.argvs()[1].starts_with(&strings(&["/usr/bin/incus", "--project", "copies", "exec"])));
    system.calls.borrow_mut().clear();
    input.as_object_mut().unwrap().remove("at");
    assert_eq!(unit_read(&system, &input).unwrap_err().code, "host.input_invalid");
    assert_eq!(system.argvs(), Vec::<Vec<String>>::new());
}

#[test]
fn unit_stability_reads_one_service_inside_a_running_guest_only() {
    let system = Guest::new();
    let input = json!({"unit": UNIT, "budget_ms": 5000, "stability": true,
        "at": {"instance": {"project": "copies", "name": "copy-1"}}});
    let answer: Value = serde_json::from_str(&unit_read(&system, &input).unwrap()).unwrap();
    assert_eq!(answer, json!({"active_state": *system.active.borrow(), "n_restarts": *system.invocation.borrow()}));
    let argvs = system.argvs();
    assert_eq!(argvs.len(), 2);
    assert_eq!(argvs[0], strings(&["/usr/bin/incus", "query", QUERY]));
    assert!(argvs[1].starts_with(&strings(&["/usr/bin/incus", "--project", "copies", "exec"])));
    assert!(argvs[1].ends_with(&strings(&[SYSTEMCTL, "show", "--property=LoadState,ActiveState,NRestarts", "--", UNIT])));

    // A guest that is not running fails the read, and nothing runs inside it.
    system.calls.borrow_mut().clear();
    *system.status.borrow_mut() = Some("Stopped");
    assert_eq!(unit_read(&system, &input).unwrap_err().code, "unit.read_failed");
    assert_eq!(system.argvs().len(), 1);

    for refused in [
        json!({"unit": "tunnel.timer", "budget_ms": 5000, "stability": true, "at": {"instance": {"project": "copies", "name": "copy-1"}}}),
        json!({"unit": UNIT, "budget_ms": 5000, "stability": true, "runtime": true, "at": {"instance": {"project": "copies", "name": "copy-1"}}}),
    ] {
        system.calls.borrow_mut().clear();
        assert_eq!(unit_read(&system, &refused).unwrap_err().code, "host.input_invalid");
        assert_eq!(system.argvs(), Vec::<Vec<String>>::new());
    }
}

impl System for Guest {
    fn unit_bus(&self) -> std::boxed::Box<dyn crate::UnitBus + '_> {
        crate::test_units::SystemctlAs::boxed(self, crate::test_units::Via::RunFor)
    }

    fn local_incus(&self) -> std::boxed::Box<dyn crate::LocalIncus + '_> {
        crate::test_incus::QueryAs::boxed(self, crate::test_incus::Via::RunClean)
    }

    fn root(&self) -> &Path {
        self.root.path()
    }

    fn run(&self, _seconds: u32, argv: &[String]) -> Result<String, String> {
        Err(format!("not the clean runner: {argv:?}"))
    }

    fn change(&self, _seconds: u32, argv: &[String]) -> Result<String, String> {
        Err(format!("not the clean runner: {argv:?}"))
    }

    fn status(&self, _seconds: u32, argv: &[String]) -> Result<(Option<i32>, Vec<u8>), String> {
        Err(format!("not the clean runner: {argv:?}"))
    }

    fn run_clean(&self, limit: Duration, argv: &[String]) -> Result<String, String> {
        if self.unlaunchable && argv.get(1).map(String::as_str) == Some("query") {
            self.calls.borrow_mut().push((limit, argv.to_vec()));
            return Err("No such file or directory (os error 2)".to_owned());
        }
        let exit = self.answer(limit, argv);
        if exit.code == Some(0) {
            Ok(String::from_utf8_lossy(&exit.stdout).into_owned())
        } else {
            Err(String::from_utf8_lossy(&exit.stderr).into_owned())
        }
    }

    fn run_for(&self, limit: Duration, argv: &[String]) -> Result<Exit, String> {
        if self.unlaunchable && argv.get(1).map(String::as_str) == Some("query") {
            self.calls.borrow_mut().push((limit, argv.to_vec()));
            return Err("No such file or directory (os error 2)".to_owned());
        }
        Ok(self.answer(limit, argv))
    }

    fn exec(&self, _seconds: u32, argv: &[String], _stdin: Option<&[u8]>) -> Result<Exit, String> {
        Err(format!("no incus file: {argv:?}"))
    }

    fn blob(&self, _sha256: &str) -> Result<Vec<u8>, String> {
        Err("no blobs".to_owned())
    }

    fn now(&self) -> Instant {
        let now = *self.clock.borrow();
        *self.clock.borrow_mut() += self.tick;
        now
    }

    fn sleep(&self, _duration: Duration) {}
}

fn at() -> Value {
    json!({"instance": {"project": "copies", "name": "copy-1"}})
}

/// `systemctl <args> -- <unit>` inside the instance, bound by `seconds` there.
fn inside(seconds: &str, verbs: &[&str]) -> Vec<String> {
    let mut argv = strings(&[
        "/usr/bin/incus",
        "--project",
        "copies",
        "exec",
        "--disable-stdin",
        "copy-1",
        "--",
        "/usr/bin/env",
        "-i",
        "/usr/bin/timeout",
        seconds,
        SYSTEMCTL,
    ]);
    argv.extend(strings(verbs));
    argv.extend(strings(&["--", UNIT]));
    argv
}

/// `systemctl <args> -- <unit>` on the Node.
fn node(args: &[&str]) -> Vec<String> {
    [strings(&[SYSTEMCTL]), strings(args), strings(&["--", UNIT])].concat()
}

fn query() -> Vec<String> {
    strings(&["/usr/bin/incus", "query", QUERY])
}

fn read(guest: &Guest, input: &Value) -> Result<Value, &'static str> {
    unit_read(guest, input)
        .map(|answer| serde_json::from_str(&answer).expect("JSON"))
        .map_err(|failure| failure.code)
}

fn restart(guest: &Guest, input: &Value) -> Result<Value, &'static str> {
    unit_restart(guest, input, Attempt::Fresh, &|_| {
        Err("no note without parity".to_owned())
    })
    .map(|answer| serde_json::from_str(&answer).expect("JSON"))
    .map_err(|failure: Failure| failure.code)
}

#[test]
fn read_at_reads_the_state_first_then_runs_the_same_two_shows_as_root_inside_with_an_empty_environment(
) {
    let guest = Guest::new();
    let answer = read(
        &guest,
        &json!({"unit": UNIT, "budget_ms": 20_000, "at": at()}),
    );
    assert_eq!(
        answer,
        Ok(
            json!({"load_state": "loaded", "active_state": "active", "unit_file_state": "enabled", "invocation_id": format!("{:032x}", 1)})
        )
    );
    assert_eq!(
        guest.argvs(),
        [query(), inside("20.000", READ_SHOW), inside("20.000", ID)]
    );
    // Each call keeps its own limit, the query's included.
    assert!(guest
        .calls
        .borrow()
        .iter()
        .all(|(limit, _)| *limit == Duration::from_secs(20)));
    // `replay: "first"` reads the same.
    let guest = Guest::new();
    assert_eq!(
        read(
            &guest,
            &json!({"unit": UNIT, "budget_ms": 20_000, "at": at(), "replay": "first"})
        ),
        answer
    );
    assert_eq!(
        guest.argvs(),
        [query(), inside("20.000", READ_SHOW), inside("20.000", ID)]
    );
}

#[test]
fn read_at_fails_an_instance_that_is_not_running_or_not_there_and_never_starts_it() {
    for status in [Some("Stopped"), Some("Frozen"), None] {
        let guest = Guest::new();
        *guest.status.borrow_mut() = status;
        assert_eq!(
            read(
                &guest,
                &json!({"unit": UNIT, "budget_ms": 1000, "at": at()})
            ),
            Err("unit.read_failed"),
            "{status:?}"
        );
        assert_eq!(guest.argvs(), [query()], "only the query ran: {status:?}");
    }
}

#[test]
fn restart_at_reads_the_state_first_then_restarts_inside_and_reads_the_new_run_back() {
    let guest = Guest::new();
    let answer = restart(
        &guest,
        &json!({"unit": UNIT, "budget_ms": 5000, "at": at()}),
    );
    assert_eq!(
        answer,
        Ok(
            json!({"state": "restarted", "invocation_id": format!("{:032x}", 2), "active_enter_timestamp_monotonic": 1100})
        )
    );
    assert_eq!(
        guest.argvs(),
        [
            query(),
            inside("5.000", RESTART_SHOW),
            inside("5.000", &["restart", "--no-block"]),
            inside("5.000", RESTART_SHOW)
        ]
    );
    // A stopped instance or one that is not there fails before any call inside.
    for status in [Some("Stopped"), None] {
        let guest = Guest::new();
        *guest.status.borrow_mut() = status;
        assert_eq!(
            restart(
                &guest,
                &json!({"unit": UNIT, "budget_ms": 5000, "at": at()})
            ),
            Err("unit.restart_failed"),
            "{status:?}"
        );
        assert_eq!(guest.argvs(), [query()]);
    }
}

#[test]
fn restart_with_reset_failed_resets_a_failed_unit_once_before_its_restart() {
    // On the Node, as main runs it: the first show reads `failed`, then `reset-failed`, then `restart --no-block`.
    let guest = Guest::new();
    *guest.active.borrow_mut() = "failed";
    assert!(restart(
        &guest,
        &json!({"unit": UNIT, "budget_ms": 5000, "reset_failed": true})
    )
    .is_ok());
    assert_eq!(
        guest.argvs(),
        [
            node(RESTART_SHOW),
            node(&["reset-failed"]),
            node(&["restart", "--no-block"]),
            node(RESTART_SHOW)
        ]
    );
    // Inside an instance, the same calls after the query.
    let guest = Guest::new();
    *guest.active.borrow_mut() = "failed";
    assert!(restart(
        &guest,
        &json!({"unit": UNIT, "budget_ms": 5000, "reset_failed": true, "at": at()})
    )
    .is_ok());
    assert_eq!(
        guest.argvs(),
        [
            query(),
            inside("5.000", RESTART_SHOW),
            inside("5.000", &["reset-failed"]),
            inside("5.000", &["restart", "--no-block"]),
            inside("5.000", RESTART_SHOW)
        ]
    );
    // A unit that is not `failed` is not reset.
    for active in ["active", "inactive", "activating"] {
        let guest = Guest::new();
        *guest.active.borrow_mut() = active;
        assert!(
            restart(
                &guest,
                &json!({"unit": UNIT, "budget_ms": 5000, "reset_failed": true})
            )
            .is_ok(),
            "{active}"
        );
        assert_eq!(
            guest.argvs(),
            [
                node(RESTART_SHOW),
                node(&["restart", "--no-block"]),
                node(RESTART_SHOW)
            ],
            "{active}"
        );
    }
}

#[test]
fn restart_with_a_reset_that_fails_answers_restart_failed_and_never_restarts() {
    let guest = Guest {
        reset_fails: true,
        ..Guest::new()
    };
    *guest.active.borrow_mut() = "failed";
    assert_eq!(
        restart(
            &guest,
            &json!({"unit": UNIT, "budget_ms": 5000, "reset_failed": true})
        ),
        Err("unit.restart_failed")
    );
    assert_eq!(guest.argvs(), [node(RESTART_SHOW), node(&["reset-failed"])]);
}

#[test]
fn without_the_options_read_and_restart_run_on_the_node_call_for_call_as_before() {
    // A failed unit without `reset_failed`, or with `false`, restarts with no reset, exactly as before the option.
    for input in [
        json!({"unit": UNIT, "budget_ms": 5000}),
        json!({"unit": UNIT, "budget_ms": 5000, "reset_failed": false}),
        json!([UNIT, false, 5000]),
    ] {
        let guest = Guest::new();
        *guest.active.borrow_mut() = "failed";
        assert_eq!(
            restart(&guest, &input),
            Ok(
                json!({"state": "restarted", "invocation_id": format!("{:032x}", 2), "active_enter_timestamp_monotonic": 1100})
            ),
            "{input}"
        );
        assert_eq!(
            guest.argvs(),
            [
                node(RESTART_SHOW),
                node(&["restart", "--no-block"]),
                node(RESTART_SHOW)
            ],
            "{input}"
        );
        assert!(guest
            .calls
            .borrow()
            .iter()
            .all(|(limit, _)| *limit == Duration::from_millis(5000)));
    }
    for input in [
        json!({"unit": UNIT, "budget_ms": 20_000}),
        json!([UNIT, 20_000]),
    ] {
        let guest = Guest::new();
        assert_eq!(
            read(&guest, &input),
            Ok(
                json!({"load_state": "loaded", "active_state": "active", "unit_file_state": "enabled", "invocation_id": format!("{:032x}", 1)})
            ),
            "{input}"
        );
        assert_eq!(guest.argvs(), [node(READ_SHOW), node(ID)], "{input}");
    }
}

#[test]
fn orders_outside_the_shape_are_refused_before_any_call() {
    let guest = Guest::new();
    let instance =
        |project: &str, name: &str| json!({"instance": {"project": project, "name": name}});
    let reads = [
        // Only an omitted `at` selects the Node; it is an object of an `instance` object, with no other field.
        json!({"unit": UNIT, "budget_ms": 1000, "at": null}),
        json!({"unit": UNIT, "budget_ms": 1000, "at": [instance("copies", "copy-1")]}),
        json!({"unit": UNIT, "budget_ms": 1000, "at": {"instance": ["copies", "copy-1"]}}),
        json!({"unit": UNIT, "budget_ms": 1000, "at": {"instance": {"project": "copies", "name": "copy-1", "user": "root"}}}),
        json!({"unit": UNIT, "budget_ms": 1000, "at": {"instance": {"project": "copies", "name": "copy-1"}, "user": "root"}}),
        json!({"unit": UNIT, "budget_ms": 1000, "at": instance("copies", "copy_1")}),
        json!({"unit": UNIT, "budget_ms": 1000, "at": instance("my_copies", "copy-1")}),
        json!({"unit": UNIT, "budget_ms": 1000, "at": instance("copies", "123")}),
        json!({"unit": "worker@1.service", "budget_ms": 1000, "at": at()}),
        json!({"unit": UNIT, "budget_ms": 999, "at": at()}),
        json!({"unit": UNIT, "budget_ms": 1000, "at": at(), "replay": "every"}),
        json!({"unit": UNIT, "budget_ms": 1000, "at": at(), "argv": ["/bin/sh"]}),
    ];
    for input in reads {
        assert_eq!(read(&guest, &input), Err("host.input_invalid"), "{input}");
        // A restart takes no `replay`, so that row is a read's alone.
        if input.get("replay").is_none() {
            assert_eq!(
                restart(&guest, &input),
                Err("host.input_invalid"),
                "{input}"
            );
        }
    }
    let parity = json!({"unit": UNIT, "budget_ms": 20_000, "parity": true, "enabled": true, "expect_invocation": "", "call_ms": 60_000, "polls": 30, "poll_ms": 1000});
    let mut restarts = Vec::new();
    // The parity restart takes neither option, whatever its value.
    for (field, value) in [
        ("at", at()),
        ("at", json!(null)),
        ("reset_failed", json!(true)),
        ("reset_failed", json!(false)),
    ] {
        let mut input = parity.clone();
        input[field] = value;
        restarts.push(input);
    }
    // `reset_failed` is a boolean, and the positional form keeps its three fields.
    restarts.extend([
        json!({"unit": UNIT, "budget_ms": 1000, "reset_failed": null}),
        json!({"unit": UNIT, "budget_ms": 1000, "reset_failed": "yes"}),
        json!({"unit": UNIT, "budget_ms": 1000, "reset_failed": 1}),
        json!([UNIT, false, 1000, true]),
        json!([UNIT, false, 1000, at()]),
    ]);
    for input in restarts {
        assert_eq!(
            restart(&guest, &input),
            Err("host.input_invalid"),
            "{input}"
        );
    }
    assert_eq!(guest.argvs(), Vec::<Vec<String>>::new());
}

#[test]
fn the_instance_state_is_queried_with_the_project_in_the_request_percent_encoded() {
    let guest = Guest::new();
    // A project name Incus admits with `:` and `@` travels encoded, so it is never read as part of the path or the query.
    let input = json!({"unit": UNIT, "budget_ms": 1000, "at": {"instance": {"project": "a:b@c", "name": "copy-1"}}});
    assert_eq!(read(&guest, &input), Err("unit.read_failed"));
    assert_eq!(
        guest.argvs(),
        [strings(&[
            "/usr/bin/incus",
            "query",
            "/1.0/instances/copy-1/state?project=a%3Ab%40c"
        ])]
    );
}

fn limits(guest: &Guest) -> Vec<Duration> {
    guest
        .calls
        .borrow()
        .iter()
        .map(|(limit, _)| *limit)
        .collect()
}

#[test]
fn restart_at_with_its_budget_spent_before_the_query_times_out_and_runs_nothing() {
    // Every read of the clock moves it by the whole budget: nothing is left once the deadline is set.
    let guest = Guest {
        tick: Duration::from_millis(5000),
        ..Guest::new()
    };
    assert_eq!(
        restart(
            &guest,
            &json!({"unit": UNIT, "budget_ms": 5000, "at": at()})
        ),
        Err("unit.restart_timeout")
    );
    assert_eq!(guest.argvs(), Vec::<Vec<String>>::new());
}

#[test]
fn restart_at_counts_a_query_or_a_reset_that_answers_at_the_deadline_as_late_and_never_restarts() {
    let guest = Guest::new();
    guest
        .costs
        .borrow_mut()
        .push(("query", Duration::from_millis(5000)));
    assert_eq!(
        restart(
            &guest,
            &json!({"unit": UNIT, "budget_ms": 5000, "at": at()})
        ),
        Err("unit.restart_timeout")
    );
    assert_eq!(guest.argvs(), [query()]);

    let guest = Guest::new();
    *guest.active.borrow_mut() = "failed";
    guest.costs.borrow_mut().extend([
        ("query", Duration::from_millis(1000)),
        ("show", Duration::from_millis(1000)),
        ("reset-failed", Duration::from_millis(3000)),
    ]);
    assert_eq!(
        restart(
            &guest,
            &json!({"unit": UNIT, "budget_ms": 5000, "at": at(), "reset_failed": true})
        ),
        Err("unit.restart_timeout")
    );
    assert_eq!(
        guest.argvs(),
        [
            query(),
            inside("4.000", RESTART_SHOW),
            inside("3.000", &["reset-failed"])
        ],
        "no restart after the deadline"
    );
}

#[test]
fn restart_at_gives_each_call_what_is_left_of_the_budget_inside_and_out() {
    let guest = Guest::new();
    *guest.active.borrow_mut() = "failed";
    guest.costs.borrow_mut().extend([
        ("query", Duration::from_millis(300)),
        ("show", Duration::from_millis(300)),
        ("reset-failed", Duration::from_millis(300)),
        ("restart", Duration::from_millis(300)),
    ]);
    assert!(restart(
        &guest,
        &json!({"unit": UNIT, "budget_ms": 5000, "at": at(), "reset_failed": true})
    )
    .is_ok());
    assert_eq!(
        guest.argvs(),
        [
            query(),
            inside("4.700", RESTART_SHOW),
            inside("4.400", &["reset-failed"]),
            inside("4.100", &["restart", "--no-block"]),
            inside("3.800", RESTART_SHOW)
        ]
    );
    assert_eq!(
        limits(&guest),
        [5000, 4700, 4400, 4100, 3800].map(Duration::from_millis),
        "the outer limit is the same as the bound inside"
    );
}

#[test]
fn both_unit_actions_fail_a_state_query_they_cannot_use_before_any_command_in_the_guest() {
    for body in [
        "",
        "not json",
        "{\"status_code\": 103}",
        "{\"status\": 103}",
        "{\"status\": null}",
        "[\"Running\"]",
    ] {
        let guest = Guest::new();
        *guest.body.borrow_mut() = Some(body);
        assert_eq!(
            read(
                &guest,
                &json!({"unit": UNIT, "budget_ms": 5000, "at": at()})
            ),
            Err("unit.read_failed"),
            "{body}"
        );
        assert_eq!(
            restart(
                &guest,
                &json!({"unit": UNIT, "budget_ms": 5000, "at": at()})
            ),
            Err("unit.restart_failed"),
            "{body}"
        );
        assert_eq!(guest.argvs(), [query(), query()], "{body}");
    }
    let guest = Guest {
        unlaunchable: true,
        ..Guest::new()
    };
    assert_eq!(
        read(
            &guest,
            &json!({"unit": UNIT, "budget_ms": 5000, "at": at()})
        ),
        Err("unit.read_failed")
    );
    assert_eq!(
        restart(
            &guest,
            &json!({"unit": UNIT, "budget_ms": 5000, "at": at()})
        ),
        Err("unit.restart_failed")
    );
    assert_eq!(guest.argvs(), [query(), query()]);
}

fn signal(guest: &Guest, input: &Value) -> Result<Value, &'static str> {
    unit_signal(guest, input)
        .map(|answer| serde_json::from_str(&answer).expect("JSON"))
        .map_err(|failure| failure.code)
}

const KILL: &[&str] = &["kill", "--kill-who=main", "--signal=SIGHUP"];

#[test]
fn signal_at_reads_the_state_first_then_signals_the_main_process_inside_once() {
    let guest = Guest::new();
    assert_eq!(
        signal(&guest, &json!({"unit": UNIT, "signal": "SIGHUP", "budget_ms": 5000, "at": at()})),
        Ok(json!({"state": "delivered", "signal": "SIGHUP", "main_pid": 42}))
    );
    assert_eq!(guest.argvs(), [query(), inside("5.000", RESTART_SHOW), inside("5.000", KILL)]);
    // A stopped instance or one that is not there fails before any call inside.
    for status in [Some("Stopped"), Some("Frozen"), None] {
        let guest = Guest::new();
        *guest.status.borrow_mut() = status;
        assert_eq!(
            signal(&guest, &json!({"unit": UNIT, "signal": "SIGHUP", "budget_ms": 5000, "at": at()})),
            Err("unit.signal_failed"),
            "{status:?}"
        );
        assert_eq!(guest.argvs(), [query()]);
    }
    // A budget spent by the query leaves nothing for the read inside: the signal times out and nothing is signalled.
    let guest = Guest::new();
    guest.costs.borrow_mut().push(("query", Duration::from_secs(5)));
    assert_eq!(
        signal(&guest, &json!({"unit": UNIT, "signal": "SIGHUP", "budget_ms": 5000, "at": at()})),
        Err("unit.signal_timeout")
    );
    assert_eq!(guest.argvs(), [query()]);
}

#[test]
fn signal_without_at_runs_on_the_node_call_for_call_as_before() {
    for input in [
        json!({"unit": UNIT, "signal": "SIGHUP", "budget_ms": 5000}),
        json!([UNIT, false, "SIGHUP", 5000]),
    ] {
        let guest = Guest::new();
        assert_eq!(
            signal(&guest, &input),
            Ok(json!({"state": "delivered", "signal": "SIGHUP", "main_pid": 42})),
            "{input}"
        );
        assert_eq!(guest.argvs(), [node(RESTART_SHOW), node(KILL)], "{input}");
    }
}

#[test]
fn signal_orders_outside_the_shape_are_refused_before_any_call() {
    let guest = Guest::new();
    let instance = |project: &str, name: &str| json!({"instance": {"project": project, "name": name}});
    for input in [
        json!({"unit": UNIT, "signal": "SIGHUP", "budget_ms": 1000, "at": null}),
        json!({"unit": UNIT, "signal": "SIGHUP", "budget_ms": 1000, "at": [instance("copies", "copy-1")]}),
        json!({"unit": UNIT, "signal": "SIGHUP", "budget_ms": 1000, "at": {"instance": {"project": "copies", "name": "copy-1", "user": "root"}}}),
        json!({"unit": UNIT, "signal": "SIGHUP", "budget_ms": 1000, "at": instance("copies", "copy_1")}),
        json!({"unit": UNIT, "signal": "SIGHUP", "budget_ms": 1000, "at": instance("my_copies", "copy-1")}),
        json!({"unit": UNIT, "signal": "SIGSTOP", "budget_ms": 1000, "at": at()}),
        json!({"unit": "worker@1.service", "signal": "SIGHUP", "budget_ms": 1000, "at": at()}),
        json!({"unit": UNIT, "signal": "SIGHUP", "budget_ms": 999, "at": at()}),
        json!([UNIT, false, "SIGHUP", 1000, at()]),
    ] {
        assert_eq!(signal(&guest, &input), Err("host.input_invalid"), "{input}");
    }
    assert_eq!(guest.argvs(), Vec::<Vec<String>>::new());
}

#[test]
fn guest_runtime_read_observes_activity_and_pending_job_in_one_bounded_call() {
    let guest = Guest::new();
    let input = json!({"unit": UNIT, "budget_ms": 5000, "runtime": true, "at": at()});
    let observed: Value = serde_json::from_str(&unit_read(&guest, &input).unwrap()).unwrap();
    assert_eq!(observed["active_state"], "active");
    assert_eq!(observed["job"], "87");
    assert_eq!(*guest.calls.borrow(), [(Duration::from_secs(5), inside("5.000", RUNTIME_SHOW))]);

    *guest.status.borrow_mut() = Some("Stopped");
    assert_eq!(unit_read(&guest, &input).unwrap_err().code, "unit.read_failed");
    assert_eq!(guest.calls.borrow().len(), 2);
}
