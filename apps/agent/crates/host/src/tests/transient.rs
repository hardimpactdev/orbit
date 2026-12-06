use super::*;

const BOOT: &str = "11111111222243338444555555555555";
const LAUNCH: &str = "11111111222243338444666666666666";
const INVOCATION: &str = "11111111222243338444777777777777";

fn setup() -> (Fake, serde_json::Value) {
    let host = Fake::new();
    host.write(
        "/proc/sys/kernel/random/boot_id",
        b"11111111-2222-4333-8444-555555555555\n",
    );
    let input = json!({
        "unit": "fixed-test.service", "boot_id": BOOT, "launch_id": LAUNCH,
        "invocation_id": INVOCATION, "budget_ms": 2000
    });
    (host, input)
}

type ManagerResult<'a> = (&'a str, &'a str, &'a str, &'a str, u32, u32, u64);

fn answer(host: &Fake, (active, sub, job, result, code, status, exit_at): ManagerResult<'_>) {
    let output = format!(
        "LoadState=loaded\nTransient=yes\nDescription=transient execution {LAUNCH}\nInvocationID={INVOCATION}\n\
         ActiveState={active}\nSubState={sub}\nJob={job}\nResult={result}\nExecMainCode={code}\n\
         ExecMainStatus={status}\nExecMainExitTimestampMonotonic={exit_at}\n"
    );
    host.answers.replace(vec![("/usr/bin/systemctl", output)]);
}

#[test]
fn transient_read_matches_the_exact_invocation_and_records_manager_results() {
    let (host, input) = setup();
    for (fields, wanted) in [
        (
            ("active", "running", "", "success", 0, 0, 0),
            json!({"state": "running"}),
        ),
        (
            ("deactivating", "stop-sigterm", "8", "success", 0, 0, 0),
            json!({"state": "pending"}),
        ),
        (
            ("active", "exited", "", "success", 1, 0, 10),
            json!({"state": "exited", "exit_code": 0, "exit_monotonic_us": 10}),
        ),
        (
            ("failed", "failed", "", "exit-code", 1, 78, 20),
            json!({"state": "exited", "exit_code": 78, "exit_monotonic_us": 20}),
        ),
        (
            ("failed", "failed", "", "signal", 2, 15, 30),
            json!({"state": "signalled", "signal": 15, "exit_monotonic_us": 30}),
        ),
        (
            ("failed", "failed", "", "timeout", 2, 9, 40),
            json!({"state": "timed_out", "exit_monotonic_us": 40}),
        ),
    ] {
        answer(&host, fields);
        let mut wanted = wanted;
        wanted["boot_id"] = json!(BOOT);
        wanted["launch_id"] = json!(LAUNCH);
        wanted["invocation_id"] = json!(INVOCATION);
        wanted["active_state"] = json!(fields.0);
        assert_eq!(transient_exec_read(&host, &input), Ok(wanted));
    }
    assert!(host
        .ran
        .borrow()
        .iter()
        .all(|args| args[1] == "show"
            && args.last().is_some_and(|last| last == "fixed-test.service")));
}

#[test]
fn transient_read_keeps_absence_distinct_from_missing_evidence_and_boot_change() {
    let (host, mut input) = setup();
    host.answers.replace(vec![(
        "/usr/bin/systemctl",
        "LoadState=not-found\nActiveState=inactive\nJob=\n".to_owned(),
    )]);
    assert_eq!(
        transient_exec_read(&host, &input),
        Ok(json!({"state": "absent", "boot_id": BOOT}))
    );
    host.answers.replace(vec![(
        "/usr/bin/systemctl",
        "LoadState=not-found\nActiveState=inactive\n".to_owned(),
    )]);
    assert_eq!(
        transient_exec_read(&host, &input)
            .expect_err("missing job evidence")
            .code,
        "transient.read_failed"
    );
    input["boot_id"] = json!(LAUNCH);
    assert_eq!(
        transient_exec_read(&host, &input),
        Ok(json!({"state": "boot_changed", "boot_id": BOOT}))
    );
    assert_eq!(
        host.ran("/usr/bin/systemctl"),
        2,
        "a different boot does not inspect a unit of that boot"
    );
}

#[test]
fn transient_read_refuses_mismatched_or_unproved_invocations() {
    let (host, mut input) = setup();
    answer(&host, ("active", "running", "", "success", 0, 0, 0));
    input["invocation_id"] = json!(LAUNCH);
    assert_eq!(
        transient_exec_read(&host, &input)
            .expect_err("different invocation")
            .code,
        "transient.identity_mismatch"
    );
    input["invocation_id"] = json!(INVOCATION);
    input["launch_id"] = json!(INVOCATION);
    assert_eq!(
        transient_exec_read(&host, &input)
            .expect_err("different launch")
            .code,
        "transient.identity_mismatch"
    );
    input["launch_id"] = json!(LAUNCH);
    answer(&host, ("active", "exited", "", "success", 1, 0, 0));
    assert_eq!(
        transient_exec_read(&host, &input)
            .expect_err("no exit time")
            .code,
        "transient.read_failed"
    );
    host.fail.replace(vec!["/usr/bin/systemctl"]);
    assert_eq!(
        transient_exec_read(&host, &input)
            .expect_err("manager read failed")
            .code,
        "transient.read_failed"
    );
    input["unit"] = json!("invalid.timer");
    assert_eq!(
        transient_exec_read(&host, &input)
            .expect_err("not a service")
            .code,
        "host.input_invalid"
    );
    assert_eq!(
        host.ran("/usr/bin/systemctl"),
        4,
        "invalid input never reaches systemd"
    );
}

struct StopSystem {
    host: Fake,
    calls: RefCell<Vec<&'static str>>,
    output: RefCell<std::collections::VecDeque<(&'static str, String)>>,
}

impl System for StopSystem {
    fn unit_bus(&self) -> std::boxed::Box<dyn crate::UnitBus + '_> {
        crate::test_units::SystemctlAs::boxed(self, crate::test_units::Via::RunClean)
    }

    fn root(&self) -> &Path {
        self.host.root()
    }

    fn run(&self, _: u32, _: &[String]) -> Result<String, String> {
        Err("use the bounded runner".to_owned())
    }

    fn change(&self, _: u32, _: &[String]) -> Result<String, String> {
        Err("use the bounded runner".to_owned())
    }

    fn status(&self, _: u32, _: &[String]) -> Result<(Option<i32>, Vec<u8>), String> {
        Err("use the bounded runner".to_owned())
    }

    fn run_clean(&self, _: std::time::Duration, argv: &[String]) -> Result<String, String> {
        let (verb, response) = self
            .output
            .borrow_mut()
            .pop_front()
            .ok_or_else(|| "unexpected systemd call".to_owned())?;
        if argv.first().map(String::as_str) != Some("/usr/bin/systemctl")
            || argv.get(1).map(String::as_str) != Some(verb)
            || !argv.ends_with(&["--".to_owned(), "fixed-test.service".to_owned()])
        {
            return Err("systemd call differed from script".to_owned());
        }
        self.calls.borrow_mut().push(verb);
        Ok(response)
    }

    fn blob(&self, _: &str) -> Result<Vec<u8>, String> {
        Err("no blobs".to_owned())
    }
}

#[test]
fn transient_stop_requires_an_exact_match_and_confirms_absence_after_stop() {
    let (host, mut input) = setup();
    input["budget_ms"] = json!(5000);
    answer(&host, ("active", "running", "", "success", 0, 0, 0));
    let running = host.answers.borrow()[0].1.clone();
    let script = StopSystem {
        host,
        calls: RefCell::default(),
        output: RefCell::new(std::collections::VecDeque::from([
            ("show", running.clone()),
            ("show", running),
            ("stop", String::new()),
            (
                "show",
                "LoadState=not-found\nActiveState=inactive\nJob=\n".to_owned(),
            ),
        ])),
    };
    let mut stale = input.clone();
    stale["invocation_id"] = json!(LAUNCH);
    assert_eq!(
        transient_exec_stop(&script, &stale)
            .expect_err("stale invocation")
            .code,
        "transient.identity_mismatch"
    );
    assert_eq!(
        transient_exec_stop(&script, &input),
        Ok(json!({
            "state": "stopped", "boot_id": BOOT, "launch_id": LAUNCH, "invocation_id": INVOCATION,
        }))
    );
    assert_eq!(*script.calls.borrow(), ["show", "show", "stop", "show"]);
}
