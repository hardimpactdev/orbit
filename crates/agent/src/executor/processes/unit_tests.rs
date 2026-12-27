//! Ported from the old Orbit agent, `apps/agent/src/commands/processes_tests.rs` (systemd cases).

use super::*;

const UNIT: &str = "orbit-process-7-web.service";

/// systemd as far as the calls use it. A call listed in `failing` fails once.
#[derive(Default)]
struct Fake {
    calls: Vec<String>,
    failing: Vec<String>,
    active: String,
    disabled: bool,
}

fn error(stderr: &str) -> Output {
    Output {
        exit_code: 1,
        stdout: String::new(),
        stderr: stderr.into(),
    }
}

impl Programs for Fake {
    fn run(&mut self, program: &str, arguments: &[&str]) -> Output {
        let call = format!("{program} {}", arguments.join(" "));
        self.calls.push(call.clone());
        if let Some(index) = self.failing.iter().position(|failing| *failing == call) {
            self.failing.remove(index);
            return error("injected failure");
        }
        match (program, arguments) {
            ("systemctl", ["is-active", _]) => Output {
                exit_code: if self.active == "active" { 0 } else { 3 },
                stdout: format!("{}\n", self.active),
                stderr: String::new(),
            },
            ("systemctl", ["is-active", "--quiet", _]) => Output {
                exit_code: if self.active == "active" { 0 } else { 3 },
                ..Output::default()
            },
            ("systemctl", ["is-enabled", "--quiet", _]) => Output {
                exit_code: i32::from(self.disabled),
                ..Output::default()
            },
            _ => Output::default(),
        }
    }

    fn read_journal(&self, _: &str, _: usize, _: usize) -> std::io::Result<Vec<u8>> {
        Ok(Vec::new())
    }
}

struct Sandbox {
    root: PathBuf,
    node: Node<Fake>,
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn sandbox() -> Sandbox {
    let root = std::env::temp_dir().join(format!("orbit-processes-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(root.join("units")).unwrap();
    Sandbox {
        node: Node {
            prefix: "orbit".into(),
            units: root.join("units"),
            candidates: root.join("candidates"),
            programs: Fake::default(),
            files: Local,
        },
        root,
    }
}

fn position(node: &Node<Fake>, call: &str) -> usize {
    node.programs
        .calls
        .iter()
        .position(|made| made == call)
        .unwrap_or_else(|| panic!("no call [{call}] in {:?}", node.programs.calls))
}

fn unit(content: &str) -> String {
    format!("[Unit]\nDescription={content}\nX-Orbit-Process-ID=7\n")
}

#[test]
fn unit_names_take_the_prefix_and_refuse_bad_names() {
    assert_eq!(unit_name("orbit", 7, "web").unwrap(), UNIT);
    assert_eq!(
        unit_name("orbit-alt", 12, "queue-1").unwrap(),
        "orbit-alt-process-12-queue-1.service"
    );
    for (id, name) in [
        (0, "web"),
        (7, ""),
        (7, "-web"),
        (7, "web-"),
        (7, "Web"),
        (7, "a/b"),
    ] {
        assert!(unit_name("orbit", id, name).is_err(), "{id} {name:?}");
    }
    assert!(unit_name("orbit", 7, &"a".repeat(64)).is_err());
}

#[test]
fn staging_leaves_an_unchanged_unit_and_writes_a_verified_candidate() {
    let mut sandbox = sandbox();
    let path = sandbox.node.units.join(UNIT);
    fs::write(&path, unit("old")).unwrap();
    sandbox.node.programs.active = "active".into();
    let unchanged = stage(&mut sandbox.node, 7, UNIT, &unit("old")).unwrap();
    assert_eq!(
        unchanged,
        Staged {
            staged: false,
            previous: true,
            state: Some("active".into()),
        }
    );
    assert!(unchanged.in_desired_state(Desired::Running));
    assert!(!unchanged.in_desired_state(Desired::Stopped));

    let staged = stage(&mut sandbox.node, 7, UNIT, &unit("new")).unwrap();
    assert_eq!((staged.staged, staged.previous), (true, true));
    assert_eq!(Change::after(&staged), Change::Replace);
    let candidate = sandbox.node.candidates.join(UNIT);
    assert_eq!(fs::read_to_string(&candidate).unwrap(), unit("new"));
    assert_eq!(fs::metadata(&candidate).unwrap().mode() & 0o777, 0o600);
    assert_eq!(fs::read_to_string(&path).unwrap(), unit("old"));

    sandbox
        .node
        .programs
        .failing
        .push(format!("systemd-analyze verify {}", candidate.display()));
    let refused = stage(&mut sandbox.node, 7, UNIT, &unit("bad"));
    assert!(matches!(
        refused,
        Err(ProcessError::CandidateInvalid { ref step, .. }) if step == "verify-unit"
    ));
    assert!(!candidate.exists());
    assert_eq!(fs::read_to_string(&path).unwrap(), unit("old"));
}

#[test]
fn a_unit_without_the_process_marker_is_never_replaced() {
    let mut sandbox = sandbox();
    let path = sandbox.node.units.join(UNIT);
    fs::write(&path, "[Unit]\nX-Orbit-Process-ID=70\n").unwrap();
    assert!(matches!(
        stage(&mut sandbox.node, 7, UNIT, &unit("new")),
        Err(ProcessError::NameCollision { ref step, .. }) if step == "inspect-unit"
    ));
    assert!(!sandbox.node.candidates.join(UNIT).exists());
    // A marker followed by a carriage return is the Process's own.
    fs::write(&path, "[Unit]\r\nX-Orbit-Process-ID=7\r\n").unwrap();
    assert!(stage(&mut sandbox.node, 7, UNIT, &unit("new")).is_ok());
}

#[test]
fn an_activated_replacement_deletes_its_backup() {
    let mut sandbox = sandbox();
    let path = sandbox.node.units.join(UNIT);
    fs::write(&path, unit("old")).unwrap();
    stage(&mut sandbox.node, 7, UNIT, &unit("new")).unwrap();
    let clear = format!("systemctl reset-failed {UNIT}");
    sandbox.node.programs.failing.push(clear.clone());
    let activated = activate(&mut sandbox.node, UNIT, Change::Replace, Desired::Running).unwrap();
    assert_eq!(activated, Activated { backup_left: false });
    assert_eq!(fs::read_to_string(&path).unwrap(), unit("new"));
    assert_eq!(fs::read_dir(&sandbox.node.candidates).unwrap().count(), 0);
    let node = &sandbox.node;
    assert!(
        position(node, "systemctl daemon-reload")
            < position(node, &format!("systemctl enable {UNIT}"))
    );
    // The replaced unit may have used up systemd's starts.
    assert!(node.programs.calls.ends_with(&[
        format!("systemctl enable {UNIT}"),
        clear,
        format!("systemctl restart {UNIT}"),
    ]));
}

#[test]
fn a_replacement_that_does_not_start_restores_the_previous_unit_and_state() {
    let mut sandbox = sandbox();
    let path = sandbox.node.units.join(UNIT);
    fs::write(&path, unit("old")).unwrap();
    sandbox.node.programs.active = "active".into();
    stage(&mut sandbox.node, 7, UNIT, &unit("new")).unwrap();
    sandbox
        .node
        .programs
        .failing
        .push(format!("systemctl restart {UNIT}"));
    let result = activate(&mut sandbox.node, UNIT, Change::Replace, Desired::Running);
    // The previous unit is back and running: the caller keeps the Process as it was.
    assert!(matches!(
        result,
        Err(ProcessError::ActivationFailed { ref step, .. }) if step == "start"
    ));
    assert_eq!(fs::read_to_string(&path).unwrap(), unit("old"));
    let calls = &sandbox.node.programs.calls;
    assert!(calls.ends_with(&[
        format!("systemctl disable --now {UNIT}"),
        "systemctl daemon-reload".to_string(),
        format!("systemctl enable {UNIT}"),
        format!("systemctl start {UNIT}"),
    ]));
}

#[test]
fn a_failed_replacement_leaves_a_stopped_unit_stopped() {
    let mut sandbox = sandbox();
    let path = sandbox.node.units.join(UNIT);
    fs::write(&path, unit("old")).unwrap();
    sandbox.node.programs.active = "inactive".into();
    sandbox.node.programs.disabled = true;
    stage(&mut sandbox.node, 7, UNIT, &unit("new")).unwrap();
    sandbox
        .node
        .programs
        .failing
        .push(format!("systemctl restart {UNIT}"));
    let result = activate(&mut sandbox.node, UNIT, Change::Replace, Desired::Running);
    assert!(matches!(
        result,
        Err(ProcessError::ActivationFailed { ref step, .. }) if step == "start"
    ));
    assert_eq!(fs::read_to_string(&path).unwrap(), unit("old"));
    let calls = &sandbox.node.programs.calls;
    assert!(
        calls.ends_with(&[
            format!("systemctl disable --now {UNIT}"),
            "systemctl daemon-reload".to_string(),
            format!("systemctl disable {UNIT}"),
        ]),
        "{calls:?}"
    );
    assert!(
        !calls
            .iter()
            .any(|call| call.contains("start ") && !call.contains("restart"))
    );
}

#[test]
fn a_new_unit_that_does_not_start_is_removed() {
    let mut sandbox = sandbox();
    let staged = stage(&mut sandbox.node, 7, UNIT, &unit("new")).unwrap();
    assert_eq!(Change::after(&staged), Change::Create);
    sandbox
        .node
        .programs
        .failing
        .push(format!("systemctl restart {UNIT}"));
    let result = activate(&mut sandbox.node, UNIT, Change::Create, Desired::Running);
    assert!(matches!(
        result,
        Err(ProcessError::StartFailed { restored: true, .. })
    ));
    assert!(!sandbox.node.units.join(UNIT).exists());
}

#[test]
fn an_unchanged_unit_that_does_not_start_is_not_reported_restored() {
    let mut sandbox = sandbox();
    let path = sandbox.node.units.join(UNIT);
    fs::write(&path, unit("old")).unwrap();
    sandbox
        .node
        .programs
        .failing
        .push(format!("systemctl restart {UNIT}"));
    let result = activate(&mut sandbox.node, UNIT, Change::Reload, Desired::Running);
    assert!(matches!(
        result,
        Err(ProcessError::StartFailed {
            restored: false,
            ..
        })
    ));
    assert_eq!(fs::read_to_string(&path).unwrap(), unit("old"));
}

#[test]
fn a_failed_reload_after_publication_puts_the_previous_unit_back() {
    let mut sandbox = sandbox();
    let path = sandbox.node.units.join(UNIT);
    fs::write(&path, unit("old")).unwrap();
    stage(&mut sandbox.node, 7, UNIT, &unit("new")).unwrap();
    sandbox
        .node
        .programs
        .failing
        .push("systemctl daemon-reload".into());
    let result = activate(&mut sandbox.node, UNIT, Change::Replace, Desired::Stopped);
    assert!(matches!(
        result,
        Err(ProcessError::ActivationFailed { ref step, .. }) if step == "daemon-reload"
    ));
    assert_eq!(fs::read_to_string(&path).unwrap(), unit("old"));
    assert!(
        !sandbox
            .node
            .programs
            .calls
            .iter()
            .any(|call| call.contains("disable"))
    );
}

#[test]
fn control_needs_the_process_unit() {
    let mut sandbox = sandbox();
    assert_eq!(
        control(&mut sandbox.node, Control::Start, 7, UNIT),
        Err(ProcessError::NotFound {
            step: "start".into()
        })
    );
    fs::write(sandbox.node.units.join(UNIT), unit("web")).unwrap();
    // systemd refuses this for a unit it has not loaded, which stops nothing.
    let clear = format!("systemctl reset-failed {UNIT}");
    sandbox.node.programs.failing.push(clear.clone());
    control(&mut sandbox.node, Control::Start, 7, UNIT).unwrap();
    control(&mut sandbox.node, Control::Restart, 7, UNIT).unwrap();
    control(&mut sandbox.node, Control::Stop, 7, UNIT).unwrap();
    assert_eq!(
        sandbox.node.programs.calls,
        [
            clear.clone(),
            format!("systemctl enable --now {UNIT}"),
            format!("systemctl enable {UNIT}"),
            clear,
            format!("systemctl restart {UNIT}"),
            format!("systemctl disable --now {UNIT}"),
        ]
    );
    sandbox
        .node
        .programs
        .failing
        .push(format!("systemctl enable {UNIT}"));
    assert!(matches!(
        control(&mut sandbox.node, Control::Restart, 7, UNIT),
        Err(ProcessError::RestartFailed { ref step, .. }) if step == "restart-enable"
    ));
}

#[test]
fn status_reads_absent_and_known_states() {
    let mut sandbox = sandbox();
    assert_eq!(status(&mut sandbox.node, 7, UNIT).unwrap(), "absent");
    fs::write(sandbox.node.units.join(UNIT), unit("web")).unwrap();
    sandbox.node.programs.active = "failed".into();
    assert_eq!(status(&mut sandbox.node, 7, UNIT).unwrap(), "failed");
    sandbox.node.programs.active = "active".into();
    assert_eq!(status(&mut sandbox.node, 7, UNIT).unwrap(), "active");
    sandbox.node.programs.active = "bogus".into();
    assert!(matches!(
        status(&mut sandbox.node, 7, UNIT),
        Err(ProcessError::StatusFailed { .. })
    ));
}

#[test]
fn removing_a_unit_stops_deletes_and_reloads() {
    let mut sandbox = sandbox();
    assert!(!remove(&mut sandbox.node, 7, UNIT).unwrap());
    assert!(sandbox.node.programs.calls.is_empty());
    fs::write(sandbox.node.units.join(UNIT), unit("web")).unwrap();
    assert!(remove(&mut sandbox.node, 7, UNIT).unwrap());
    assert!(!sandbox.node.units.join(UNIT).exists());
    assert_eq!(
        sandbox.node.programs.calls,
        [
            format!("systemctl disable --now {UNIT}"),
            "systemctl daemon-reload".to_string(),
            format!("systemctl reset-failed {UNIT}"),
        ]
    );
    fs::write(
        sandbox.node.units.join(UNIT),
        "[Unit]\nX-Orbit-Process-ID=8\n",
    )
    .unwrap();
    assert!(matches!(
        remove(&mut sandbox.node, 7, UNIT),
        Err(ProcessError::NameCollision { .. })
    ));
    assert!(sandbox.node.units.join(UNIT).exists());
}

#[test]
fn errors_name_the_code_step_and_end_of_stderr() {
    let e = ProcessError::RestartFailed {
        step: "restart".into(),
        output: error(&format!("{}tail", "x".repeat(4000))),
    };
    let text = e.to_string();
    assert!(text.starts_with(
        "process.restart_failed: the Process did not restart (step restart, exit 1): "
    ));
    assert!(text.ends_with("tail"));
    assert!(text.len() < 2200);
}

#[test]
fn error_display_redacts_colored_tokens_and_pem_blocks_before_truncating() {
    let pem = format!(
        "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n\x1b[31mghp_0123456789abcdefghijABCDEFGHIJ\x1b[0m denied",
        "SECRETKEYMATERIAL\n".repeat(200)
    );
    let text = ProcessError::RestartFailed {
        step: "restart".into(),
        output: error(&pem),
    }
    .to_string();
    assert!(!text.contains("SECRETKEYMATERIAL"), "{text}");
    assert!(!text.contains("ghp_"), "{text}");
    assert!(text.contains("[REDACTED]"), "{text}");
    assert!(text.ends_with("denied"), "{text}");

    let pem_tail = "MIIEvQIBADANBgkqhkiG9w0BAQEFAASC\n-----END PRIVATE KEY-----\nafter";
    let text = ProcessError::RestartFailed {
        step: "restart".into(),
        output: error(pem_tail),
    }
    .to_string();
    assert!(!text.contains("MIIEvQIBADAN"), "{text}");
    assert!(text.ends_with("after"), "{text}");
}
