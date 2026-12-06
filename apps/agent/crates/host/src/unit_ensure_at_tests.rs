//! `systemd.unit.ensure` with `at`: the strict calls inside one running Incus instance, and `daemon-reload` when systemd
//! reports `NeedDaemonReload=yes` for the unit there.

use std::cell::RefCell;
use std::path::Path;
use std::time::Duration;

use serde_json::{json, Value};

use crate::{strings, unit_ensure, unit_ensure_answer, Exit, System};

const QUERY: &str = "/1.0/instances/copy-1/state?project=copies";

/// One unit inside one instance: its state, whether its file changed since systemd loaded it, and every argv with its limit.
struct Guest {
    root: tempfile::TempDir,
    status: Option<&'static str>,
    active: RefCell<&'static str>,
    invocation: RefCell<&'static str>,
    file: RefCell<&'static str>,
    need_reload: RefCell<&'static str>,
    reload_fails: bool,
    /// Whether `daemon-reload` leaves systemd still asking for one.
    reload_sticks: bool,
    environment: RefCell<String>,
    calls: RefCell<Vec<(Duration, Vec<String>)>>,
}

impl Guest {
    fn new(active: &'static str, file: &'static str, need_reload: &'static str) -> Self {
        Self {
            root: tempfile::tempdir().expect("a scratch root"),
            status: Some("Running"),
            active: RefCell::new(active),
            invocation: RefCell::new("before"),
            file: RefCell::new(file),
            need_reload: RefCell::new(need_reload),
            reload_fails: false,
            reload_sticks: false,
            environment: RefCell::default(),
            calls: RefCell::default(),
        }
    }

    fn argvs(&self) -> Vec<Vec<String>> {
        self.calls.borrow().iter().map(|(_, argv)| argv.clone()).collect()
    }
}

fn exec_prefix(seconds: &str) -> Vec<String> {
    strings(&["/usr/bin/incus", "--project", "copies", "exec", "--disable-stdin", "copy-1", "--", "/usr/bin/env", "-i", "/usr/bin/timeout", seconds])
}

impl System for Guest {
    fn local_incus(&self) -> std::boxed::Box<dyn crate::LocalIncus + '_> {
        crate::test_incus::QueryAs::boxed(self, crate::test_incus::Via::RunFor)
    }

    fn root(&self) -> &Path {
        self.root.path()
    }

    fn run(&self, _seconds: u32, argv: &[String]) -> Result<String, String> {
        Err(format!("the plain runner: {argv:?}"))
    }

    fn change(&self, _seconds: u32, _argv: &[String]) -> Result<String, String> {
        Err("the changing runner".to_owned())
    }

    fn status(&self, _seconds: u32, _argv: &[String]) -> Result<(Option<i32>, Vec<u8>), String> {
        Err("no status".to_owned())
    }

    fn run_clean(&self, _limit: Duration, _argv: &[String]) -> Result<String, String> {
        Err("the clean runner".to_owned())
    }

    fn run_for(&self, limit: Duration, argv: &[String]) -> Result<Exit, String> {
        self.calls.borrow_mut().push((limit, argv.to_vec()));
        let done = |stdout: String| Ok(Exit { code: Some(0), stdout: stdout.into_bytes(), stderr: Vec::new() });
        let error = |message: &str| Ok(Exit { code: Some(1), stdout: Vec::new(), stderr: message.as_bytes().to_vec() });
        if argv == strings(&["/usr/bin/incus", "query", QUERY]) || argv == strings(&["/usr/bin/incus", "query", &format!("local:{QUERY}")]) {
            return match self.status {
                Some(status) => done(json!({"status": status}).to_string()),
                None => error("Error: Instance not found"),
            };
        }
        let prefix = exec_prefix(&crate::at::seconds(limit));
        let mut local = prefix.clone();
        local[5] = "local:copy-1".to_owned();
        let Some(inner) = argv.strip_prefix(prefix.as_slice()).or_else(|| argv.strip_prefix(local.as_slice())) else {
            return error("not inside the instance");
        };
        let inner: Vec<&str> = inner.iter().map(String::as_str).collect();
        match inner.as_slice() {
            ["/usr/bin/systemctl", "show-environment"] => done(self.environment.borrow().clone()),
            ["/usr/bin/systemctl", "set-environment", "--", assignment] => {
                *self.environment.borrow_mut() = format!("{assignment}\n");
                done(String::new())
            }

            ["/usr/bin/systemctl", "daemon-reload"] if self.reload_fails => error("Failed to reload daemon"),
            ["/usr/bin/systemctl", "daemon-reload"] => {
                if !self.reload_sticks {
                    *self.need_reload.borrow_mut() = "no";
                }
                done(String::new())
            }
            ["/usr/bin/systemctl", "show", .., "--", "web.service"] => {
                let reload = if inner.contains(&"--property=NeedDaemonReload") && *self.need_reload.borrow() != "omitted" { format!("NeedDaemonReload={}\n", self.need_reload.borrow()) } else { String::new() };
                done(format!("LoadState=loaded\nActiveState={}\nSubState=x\nUnitFileState={}\nNextElapseUSecRealtime=\nInvocationID={}\n{reload}", self.active.borrow(), self.file.borrow(), self.invocation.borrow()))
            }
            ["/usr/bin/systemctl", "try-restart", "--", "web.service"] => {
                if *self.active.borrow() == "active" {
                    self.invocation.replace("after");
                }
                done(String::new())
            }
            ["/usr/bin/systemctl", "enable", "--", "web.service"] => {
                *self.file.borrow_mut() = "enabled";
                done(String::new())
            }
            ["/usr/bin/systemctl", "disable", "--", "web.service"] => {
                *self.file.borrow_mut() = "disabled";
                done(String::new())
            }
            ["/usr/bin/systemctl", "start", "--", "web.service"] => {
                *self.active.borrow_mut() = "active";
                done(String::new())
            }
            ["/usr/bin/systemctl", "stop", "--", "web.service"] => {
                *self.active.borrow_mut() = "inactive";
                done(String::new())
            }
            _ => error("an unexpected call"),
        }
    }

    fn blob(&self, _sha256: &str) -> Result<Vec<u8>, String> {
        Err("no blobs".to_owned())
    }
}

#[test]
fn forced_manager_reload_addresses_only_the_running_local_guest() {
    let order = json!({
        "at": {"instance": {"project": "copies", "name": "copy-1"}},
        "reloaded": true,
        "budget_ms": 5000,
        "force": true,
    });
    let guest = Guest::new("active", "enabled", "no");
    assert_eq!(crate::manager_ensure(&guest, &order), Ok(1));
    let mut reload = exec_prefix("5.000");
    reload[5] = "local:copy-1".to_owned();
    reload.extend(strings(&["/usr/bin/systemctl", "daemon-reload"]));
    let query = strings(&["/usr/bin/incus", "query", &format!("local:{QUERY}")]);
    assert_eq!(guest.argvs(), vec![query.clone(), reload]);

    let mut stopped = Guest::new("inactive", "enabled", "no");
    stopped.status = Some("Stopped");
    assert_eq!(crate::manager_ensure(&stopped, &order).unwrap_err().code, "manager.ensure_failed");
    assert_eq!(stopped.argvs(), vec![query]);
}

fn at() -> Value {
    json!({"instance": {"project": "copies", "name": "copy-1"}})
}

fn order(fields: &Value) -> Value {
    let mut input = json!({"unit": "web.service", "enabled": true, "state": "running", "budget_ms": 20000, "strict": true, "at": at()});
    input.as_object_mut().expect("object").extend(fields.as_object().expect("object").clone());
    input
}

fn inside(args: &[&str]) -> Vec<String> {
    [exec_prefix("20.000"), strings(&["/usr/bin/systemctl"]), strings(args)].concat()
}

fn show() -> Vec<String> {
    inside(&[
        "show",
        "--property=LoadState",
        "--property=ActiveState",
        "--property=SubState",
        "--property=UnitFileState",
        "--property=NextElapseUSecRealtime",
        "--property=NeedDaemonReload",
        "--",
        "web.service",
    ])
}

fn query() -> Vec<String> {
    strings(&["/usr/bin/incus", "query", QUERY])
}

#[test]
fn ensure_at_reads_the_state_first_then_runs_the_strict_calls_inside_with_their_limit() {
    let guest = Guest::new("inactive", "disabled", "no");
    assert_eq!(unit_ensure(&guest, &order(&json!({}))), Ok(2));
    assert_eq!(guest.argvs(), [query(), show(), inside(&["enable", "--", "web.service"]), inside(&["start", "--", "web.service"]), show()]);
    assert!(guest.calls.borrow().iter().all(|(limit, _)| *limit == Duration::from_secs(20)));
    // Disable and stop, the other way.
    let guest = Guest::new("active", "enabled", "no");
    assert_eq!(unit_ensure(&guest, &order(&json!({"enabled": false, "state": "stopped"}))), Ok(2));
    assert_eq!(guest.argvs(), [query(), show(), inside(&["disable", "--", "web.service"]), inside(&["stop", "--", "web.service"]), show()]);
    // A unit already in its state changes nothing.
    let guest = Guest::new("active", "enabled", "no");
    assert_eq!(unit_ensure(&guest, &order(&json!({}))), Ok(0));
    assert_eq!(guest.argvs(), [query(), show(), show()]);
}

#[test]
fn ensure_at_reloads_systemd_once_when_the_unit_needs_it_and_takes_the_read_after_it() {
    let guest = Guest::new("active", "enabled", "yes");
    let answer = unit_ensure_answer(&guest, &order(&json!({"report": true}))).expect("an answer");
    assert_eq!(answer.changes, 1);
    assert_eq!(guest.argvs(), [query(), show(), inside(&["daemon-reload"]), show(), show()]);
    let report: Value = serde_json::from_str(&answer.report.expect("a report")).expect("json");
    assert_eq!(report["changes"], 1);
    // A failed reload is a failed change, and nothing else runs.
    let mut guest = Guest::new("active", "enabled", "yes");
    guest.reload_fails = true;
    assert_eq!(unit_ensure(&guest, &order(&json!({}))).map_err(|failure| failure.code), Err("unit.apply_failed"));
    assert_eq!(guest.argvs(), [query(), show(), inside(&["daemon-reload"])]);
}

#[test]
fn ensure_at_fails_an_instance_that_is_not_running_before_any_call_inside() {
    for status in [Some("Stopped"), Some("Frozen"), None] {
        let mut guest = Guest::new("inactive", "disabled", "no");
        guest.status = status;
        assert_eq!(unit_ensure(&guest, &order(&json!({}))).map_err(|failure| failure.code), Err("unit.apply_failed"), "{status:?}");
        assert_eq!(guest.argvs(), [query()], "{status:?}");
    }
}

#[test]
fn ensure_at_refuses_orders_outside_its_shape_before_any_call() {
    let guest = Guest::new("inactive", "disabled", "no");
    let instance = |project: &str, name: &str| json!({"instance": {"project": project, "name": name}});
    for input in [
        // `at` takes the strict form alone.
        json!({"unit": "web.service", "enabled": true, "state": "running", "budget_ms": 20000, "at": at()}),
        order(&json!({"strict": false})),
        order(&json!({"at": null})),
        order(&json!({"at": [at()]})),
        order(&json!({"at": instance("copies", "copy_1")})),
        order(&json!({"at": instance("my_copies", "copy-1")})),
        order(&json!({"at": {"instance": {"project": "copies", "name": "copy-1", "socket": "/x"}}})),
        order(&json!({"unit": "-web.service"})),
        json!(["web.service", true, "running", 20000, at()]),
    ] {
        assert_eq!(unit_ensure(&guest, &input).map_err(|failure| failure.code), Err("host.input_invalid"), "{input}");
    }
    assert_eq!(guest.argvs(), Vec::<Vec<String>>::new());
}

#[test]
fn ensure_at_requires_a_recognised_need_daemon_reload_and_a_final_no() {
    // Missing or not one of systemd's two answers: the first read fails, and nothing changes.
    for value in ["omitted", "", "maybe", "Yes"] {
        let guest = Guest::new("inactive", "disabled", value);
        assert_eq!(unit_ensure(&guest, &order(&json!({}))).map_err(|failure| failure.code), Err("unit.apply_failed"), "{value}");
        assert_eq!(guest.argvs(), [query(), show()], "{value}");
    }
    // A reload after which systemd still asks for one is not convergence.
    let mut guest = Guest::new("active", "enabled", "yes");
    guest.reload_sticks = true;
    assert_eq!(unit_ensure(&guest, &order(&json!({}))).map_err(|failure| failure.code), Err("unit.state_mismatch"));
    assert_eq!(guest.argvs(), [query(), show(), inside(&["daemon-reload"]), show(), show()]);
}

#[test]
fn try_restart_in_the_guest_replaces_only_the_pinned_active_run() {
    let order = json!({
        "unit": "web.service",
        "enabled": true,
        "budget_ms": 20000,
        "try_restart": true,
        "from_invocation": "before",
        "at": at(),
    });
    let active = Guest::new("active", "disabled", "no");
    assert_eq!(unit_ensure(&active, &order).expect("restart"), 1);
    assert_eq!(unit_ensure(&active, &order).expect("replay"), 0);
    assert_eq!(*active.invocation.borrow(), "after");
    let argv = inside(&["try-restart", "--", "web.service"]);
    assert_eq!(active.argvs().iter().filter(|call| **call == argv).count(), 1);
    assert_eq!(*active.file.borrow(), "disabled");

    let inactive = Guest::new("inactive", "disabled", "no");
    assert_eq!(unit_ensure(&inactive, &order).expect("inactive unit"), 0);
    assert!(!inactive.argvs().contains(&argv));
    assert_eq!(*inactive.active.borrow(), "inactive");

    let mut stopped = Guest::new("inactive", "disabled", "no");
    stopped.status = Some("Stopped");
    assert_eq!(
        unit_ensure(&stopped, &order).expect_err("stopped guest").code,
        "unit.apply_failed"
    );
    assert_eq!(stopped.argvs(), [strings(&["/usr/bin/incus", "query", QUERY])]);
}

#[test]
fn guest_unit_activity_omits_boot_changes_for_a_static_unit() {
    let guest = Guest::new("active", "static", "yes");
    let mut input = order(&json!({"state": "stopped"}));
    input.as_object_mut().unwrap().remove("enabled");
    assert_eq!(unit_ensure(&guest, &input).unwrap(), 1);
    input["state"] = json!("running");
    assert_eq!(unit_ensure(&guest, &input).unwrap(), 1);
    assert_eq!(*guest.file.borrow(), "static");
    assert!(guest.argvs().contains(&inside(&["stop", "--", "web.service"])));
    assert!(guest.argvs().contains(&inside(&["start", "--", "web.service"])));
    assert!(!guest.argvs().iter().flatten().any(|arg| matches!(arg.as_str(), "enable" | "disable" | "daemon-reload")));

    input["enabled"] = Value::Null;
    assert_eq!(unit_ensure(&guest, &input).unwrap_err().code, "host.input_invalid");
    input.as_object_mut().unwrap().remove("enabled");
    input.as_object_mut().unwrap().remove("at");
    assert_eq!(unit_ensure(&guest, &input).unwrap_err().code, "host.input_invalid");
}

#[test]
fn manager_environment_converges_one_variable_in_the_named_guest() {
    let guest = Guest::new("active", "enabled", "no");
    let input = json!({
        "at": {"instance": {"project": "copies", "name": "copy-1"}},
        "budget_ms": 5000,
        "environment": {"name": "NO_PROXY", "value": "127.0.0.1,10.45.0.0/24"}
    });
    let args = |tail: &[&str]| {
        let mut argv = exec_prefix("5.000");
        argv[5] = "local:copy-1".to_owned();
        argv.extend(strings(tail));
        argv
    };
    let show = args(&["/usr/bin/systemctl", "show-environment"]);
    let set = args(&["/usr/bin/systemctl", "set-environment", "--", "NO_PROXY=127.0.0.1,10.45.0.0/24"]);
    assert_eq!(crate::manager_ensure(&guest, &input), Ok(1));
    assert_eq!(crate::manager_ensure(&guest, &input), Ok(0));
    assert_eq!(guest.argvs(), [show.clone(), set, show.clone(), show]);
}
