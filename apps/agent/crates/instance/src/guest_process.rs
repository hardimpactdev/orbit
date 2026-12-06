//! Lifecycle of one transient systemd service inside an identified guest.
//! The caller owns the workflow, waits on the invocation and removes the unit.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{Failure, INCUS, System};

const READ_PROPERTIES: &str =
    "LoadState,Description,InvocationID,ActiveState,SubState,Result,ExecMainCode,ExecMainStatus";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Service {
    project: String,
    name: String,
    generation: String,
    unit: String,
    token: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Launch {
    service: Service,
    uid: u32,
    gid: u32,
    directory: String,
    argv: Vec<String>,
    seconds: u32,
    /// The service's whole environment besides what systemd sets (feature `systemd.guest_service.environment`). Names are
    /// shell identifiers; values hold no line break or NUL. Systemd expands no `$` here, and `%` is escaped.
    #[serde(default)]
    environment: std::collections::BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Locate {
    service: Service,
    invocation: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Inspect {
    service: Service,
    invocation: Option<String>,
    #[serde(default)]
    wait_seconds: u8,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
struct Observation {
    invocation: String,
    state: String,
    result: String,
    exit_code: Option<i32>,
}

fn invalid() -> Failure {
    Failure::new(
        "systemd.guest_service_invalid",
        "invalid guest process input",
    )
}

fn unavailable() -> Failure {
    Failure::new(
        "systemd.guest_service_unavailable",
        "guest process could not be observed",
    )
}

fn stale() -> Failure {
    Failure::new(
        "systemd.guest_service_stale",
        "the guest or invocation changed",
    )
}

fn hex(value: &str, digits: usize) -> bool {
    value.len() == digits
        && value
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        && value.bytes().any(|byte| byte != b'0')
}

fn uuid(value: &str) -> bool {
    let parts: Vec<_> = value.split('-').collect();
    parts.len() == 5
        && parts.iter().zip([8, 4, 4, 4, 12]).all(|(part, digits)| {
            part.len() == digits
                && part
                    .bytes()
                    .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
        })
        && value.bytes().any(|byte| byte != b'0' && byte != b'-')
}

fn slug(value: &str) -> bool {
    (1..=63).contains(&value.len())
        && value.split('-').all(|segment| {
            !segment.is_empty()
                && segment
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        })
}

fn path(value: &str) -> bool {
    value.len() <= 4096
        && !value.contains(['\n', '\r', '\0'])
        && value.strip_prefix('/').is_some_and(|rest| {
            rest.split('/')
                .all(|part| !part.is_empty() && part.len() <= 255 && !matches!(part, "." | ".."))
        })
}

impl Service {
    fn validate(&self) -> Result<(), Failure> {
        if slug(&self.project)
            && slug(&self.name)
            && uuid(&self.generation)
            && hex(&self.token, 32)
            && self.unit.strip_suffix(".service").is_some_and(slug)
            && self.unit.ends_with(&format!("-{}.service", self.token))
        {
            Ok(())
        } else {
            Err(invalid())
        }
    }

    fn assert_generation(&self, system: &impl System) -> Result<(), Failure> {
        let argv = [
            INCUS,
            "config",
            "get",
            &self.name,
            "volatile.uuid",
            "--project",
            &self.project,
        ]
        .map(str::to_owned);
        let observed = system.run(3, &argv, None).map_err(|_| unavailable())?;
        if observed.trim() != self.generation {
            return Err(stale());
        }
        Ok(())
    }

    fn exec(&self, system: &impl System, command: &[String]) -> Result<String, Failure> {
        let mut argv = [
            INCUS,
            "exec",
            &self.name,
            "--project",
            &self.project,
            "--mode",
            "non-interactive",
            "--",
        ]
        .map(str::to_owned)
        .to_vec();
        argv.extend_from_slice(command);
        system.run(5, &argv, None).map_err(|_| unavailable())
    }

    fn description(&self) -> String {
        format!("Guest process {}", self.token)
    }

    fn observe(&self, system: &impl System) -> Result<Option<Observation>, Failure> {
        let list = [
            "/usr/bin/systemctl",
            "list-units",
            "--all",
            "--full",
            "--plain",
            "--no-legend",
            "--no-pager",
            "--",
            &self.unit,
        ]
        .map(str::to_owned);
        if self.exec(system, &list)?.trim().is_empty() {
            return Ok(None);
        }
        let argv = [
            "/usr/bin/systemctl",
            "show",
            "--property",
            READ_PROPERTIES,
            "--",
            &self.unit,
        ]
        .map(str::to_owned);
        let output = self.exec(system, &argv)?;
        let properties: BTreeMap<_, _> = output
            .lines()
            .filter_map(|line| line.split_once('='))
            .collect();
        if properties.get("LoadState") == Some(&"not-found") {
            return Ok(None);
        }
        if properties.get("LoadState") != Some(&"loaded")
            || properties.get("Description") != Some(&self.description().as_str())
        {
            return Err(stale());
        }
        let invocation = properties
            .get("InvocationID")
            .filter(|value| hex(value, 32))
            .ok_or_else(unavailable)?;
        let active = properties.get("ActiveState").ok_or_else(unavailable)?;
        let substate = properties.get("SubState").ok_or_else(unavailable)?;
        let final_state = matches!(*active, "inactive" | "failed") || *substate == "exited";
        let result = if final_state {
            match properties.get("Result").copied() {
                Some(
                    result @ ("success" | "exit-code" | "signal" | "core-dump" | "timeout"
                    | "resources" | "oom-kill"),
                ) => result,
                _ => return Err(unavailable()),
            }
        } else {
            "pending"
        };
        let exit_code = if final_state && properties.get("ExecMainCode") == Some(&"1") {
            Some(
                properties
                    .get("ExecMainStatus")
                    .and_then(|code| code.parse().ok())
                    .ok_or_else(unavailable)?,
            )
        } else {
            None
        };
        Ok(Some(Observation {
            invocation: (*invocation).into(),
            state: if *active == "failed" {
                "failed"
            } else if final_state {
                "finished"
            } else {
                "running"
            }
            .into(),
            result: result.into(),
            exit_code,
        }))
    }
}

/// At most 32 variables with shell-identifier names and single-line values of at most 1 KiB each.
fn environment(variables: &std::collections::BTreeMap<String, String>) -> bool {
    variables.len() <= 32
        && variables.iter().all(|(name, value)| {
            (1..=64).contains(&name.len())
                && name.bytes().enumerate().all(|(index, byte)| {
                    byte == b'_' || byte.is_ascii_uppercase() || (index > 0 && byte.is_ascii_digit())
                })
                && value.len() <= 1024
                && !value.contains(['\n', '\r', '\0'])
        })
}

/// Starts a transient service for a non-privileged guest user and returns its invocation.
/// Standard streams are discarded. The signed result carries only systemd's typed exit facts.
///
/// # Errors
///
/// The input, guest, vacant unit name, or exact invocation could not be established.
pub fn start(system: &impl System, input: &Value) -> Result<Value, Failure> {
    let input: Launch = serde_json::from_value(input.clone()).map_err(|_| invalid())?;
    input.service.validate()?;
    if input.uid < 1000
        || input.gid < 1000
        || !(1..=3600).contains(&input.seconds)
        || !path(&input.directory)
        || !(1..=32).contains(&input.argv.len())
        || input
            .argv
            .iter()
            .any(|arg| arg.len() > 1024 || arg.contains(['\n', '\r', '\0']))
        || !input
            .argv
            .first()
            .is_some_and(|executable| path(executable))
        || !environment(&input.environment)
    {
        return Err(invalid());
    }
    input.service.assert_generation(system)?;
    if input.service.observe(system)?.is_some() {
        return Err(stale());
    }
    let mut argv = [
        "/usr/bin/systemd-run".into(),
        "--quiet".into(),
        "--service-type=exec".into(),
        "--remain-after-exit".into(),
        "--expand-environment=no".into(),
        format!("--unit={}", input.service.unit),
        format!("--description={}", input.service.description()),
        format!("--uid={}", input.uid),
        format!("--gid={}", input.gid),
        format!("--working-directory={}", input.directory.replace('%', "%%")),
    ]
    .to_vec();
    argv.extend(input.environment.iter().map(|(name, value)| format!("--setenv={name}={}", value.replace('%', "%%"))));
    argv.extend([
        format!("--property=RuntimeMaxSec={}s", input.seconds),
        "--property=TimeoutStartSec=5s".into(),
        "--property=TimeoutStopSec=5s".into(),
        "--property=KillMode=control-group".into(),
        "--property=StandardInput=null".into(),
        "--property=StandardOutput=null".into(),
        "--property=StandardError=null".into(),
        "--property=NoNewPrivileges=yes".into(),
        "--".into(),
    ]);
    argv.extend(input.argv.iter().map(|arg| arg.replace('%', "%%")));
    let launch = input.service.exec(system, &argv);
    input.service.assert_generation(system)?;
    let Some(observed) = input.service.observe(system)? else {
        launch?;
        return Err(unavailable());
    };
    serde_json::to_value(observed).map_err(|_| unavailable())
}

/// Reads the running or exited state of the identified service without returning process streams.
/// Pass the invocation ID when available. The read can discover its ID after an ambiguous start.
///
/// # Errors
///
/// The guest or invocation does not match the admitted identity.
pub fn read(system: &impl System, input: &Value) -> Result<Value, Failure> {
    let input: Inspect = serde_json::from_value(input.clone()).map_err(|_| invalid())?;
    input.service.validate()?;
    if input.invocation.as_deref().is_some_and(|id| !hex(id, 32))
        || input.wait_seconds > 3
        || (input.wait_seconds > 0 && input.invocation.is_none())
    {
        return Err(invalid());
    }
    input.service.assert_generation(system)?;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(input.wait_seconds.into());
    let observed = loop {
        let current = input.service.observe(system)?;
        if current.as_ref().is_none_or(|value| value.state != "running")
            || std::time::Instant::now() >= deadline {
            break current;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    if input.invocation.as_ref().is_some_and(|expected| {
        observed
            .as_ref()
            .is_none_or(|current| &current.invocation != expected)
    }) {
        return Err(stale());
    }
    input.service.assert_generation(system)?;
    serde_json::to_value(observed).map_err(|_| unavailable())
}

/// Stops and removes a transient service only if it still has the expected invocation.
///
/// # Errors
///
/// The guest or invocation changed, or the service could not be stopped.
pub fn stop(system: &impl System, input: &Value) -> Result<Value, Failure> {
    let input: Locate = serde_json::from_value(input.clone()).map_err(|_| invalid())?;
    input.service.validate()?;
    if !hex(&input.invocation, 32) {
        return Err(invalid());
    }
    input.service.assert_generation(system)?;
    if let Some(observed) = input.service.observe(system)? {
        if observed.invocation != input.invocation {
            return Err(stale());
        }
        let command = if observed.state == "failed" {
            "reset-failed"
        } else {
            "stop"
        };
        let argv = ["/usr/bin/systemctl", command, "--", &input.service.unit].map(str::to_owned);
        input.service.exec(system, &argv)?;
    }
    input.service.assert_generation(system)?;
    if input.service.observe(system)?.is_some() {
        return Err(unavailable());
    }
    Ok(serde_json::json!({"invocation":input.invocation,"state":"removed"}))
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, collections::VecDeque};

    use serde_json::json;

    use super::*;

    const GENERATION: &str = "42f89616-bdb8-4ef6-81fc-db95020abad1";
    const TOKEN: &str = "ba292110ba414ac6a11e39c77f04e136";
    const INVOCATION: &str = "fa69087f017781b7ee3b6b18c3602c4a";

    struct Guest {
        replies: RefCell<VecDeque<String>>,
        commands: RefCell<Vec<Vec<String>>>,
    }

    impl Guest {
        fn new(replies: &[&str]) -> Self {
            Self {
                replies: RefCell::new(replies.iter().map(|reply| (*reply).to_owned()).collect()),
                commands: RefCell::default(),
            }
        }
    }

    impl System for Guest {
        fn run(&self, _: u32, argv: &[String], stdin: Option<&[u8]>) -> Result<String, String> {
            if stdin.is_some() {
                return Err("unexpected stdin".into());
            }
            self.commands.borrow_mut().push(argv.to_vec());
            self.replies
                .borrow_mut()
                .pop_front()
                .ok_or("unexpected call".into())
        }

        fn blob(&self, _: &str) -> Result<Vec<u8>, String> {
            unreachable!()
        }

        fn read(&self, _: &str) -> Result<Vec<u8>, String> {
            unreachable!()
        }
    }

    fn service() -> Value {
        json!({"project":"instances", "name":"instance-27","generation":GENERATION,
            "unit":format!("check-{TOKEN}.service"), "token":TOKEN})
    }

    fn status(invocation: &str) -> String {
        format!(
            "LoadState=loaded\nDescription=Guest process {TOKEN}\nInvocationID={invocation}\nActiveState=active\nSubState=exited\nResult=success\nExecMainCode=1\nExecMainStatus=0\n"
        )
    }

    #[test]
    fn launches_only_in_the_current_guest_and_reports_exit_of_its_invocation() {
        let held = status(INVOCATION);
        let guest = Guest::new(&[GENERATION, "", "", GENERATION, "present", &held]);
        let input = json!({"service":service(), "uid":1001, "gid":1001, "directory":"/srv/workspace",
            "argv":["/usr/bin/true"], "seconds":2});
        assert_eq!(
            start(&guest, &input).unwrap(),
            json!({"invocation":INVOCATION, "state":"finished", "result":"success", "exit_code":0})
        );
        let commands = guest.commands.borrow();
        assert!(commands[2].iter().any(|arg| arg == "--uid=1001"));
        assert!(
            commands[2]
                .iter()
                .any(|arg| arg == "--property=RuntimeMaxSec=2s")
        );
        assert!(
            commands[2]
                .iter()
                .any(|arg| arg == "--property=StandardOutput=null")
        );
    }

    #[test]
    fn sets_the_admitted_environment_with_specifiers_escaped() {
        let held = status(INVOCATION);
        let guest = Guest::new(&[GENERATION, "", "", GENERATION, "present", &held]);
        let input = json!({"service":service(), "uid":1001, "gid":1001, "directory":"/srv/workspace",
            "argv":["/bin/bash", "-lc", "true"], "seconds":3600,
            "environment":{"HOME":"/home/agent", "ORBIT_SEED_PATH":"", "PCT":"50%"}});
        start(&guest, &input).unwrap();
        let commands = guest.commands.borrow();
        for expected in ["--setenv=HOME=/home/agent", "--setenv=ORBIT_SEED_PATH=", "--setenv=PCT=50%%"] {
            assert!(commands[2].iter().any(|arg| arg == expected), "{expected}");
        }
        let separator = commands[2].iter().position(|arg| arg == "--").unwrap();
        assert!(commands[2][..separator].iter().all(|arg| !arg.starts_with("/bin/bash")));
    }

    #[test]
    fn refuses_an_environment_it_cannot_pass_as_is() {
        for environment in [json!({"lower":"x"}), json!({"1X":"x"}), json!({"X":"a\nb"}), json!({"X-Y":"x"})] {
            let guest = Guest::new(&[]);
            let input = json!({"service":service(), "uid":1001, "gid":1001, "directory":"/srv/workspace",
                "argv":["/usr/bin/true"], "seconds":2, "environment":environment});
            assert_eq!(start(&guest, &input).unwrap_err().code, invalid().code, "{environment}");
        }
    }

    #[test]
    fn rejects_a_mismatched_invocation_without_stopping_it() {
        let held = status(INVOCATION);
        let guest = Guest::new(&[GENERATION, "present", &held]);
        let input = json!({"service":service(), "invocation":TOKEN});
        assert_eq!(
            stop(&guest, &input).unwrap_err().code,
            "systemd.guest_service_stale"
        );
        assert!(
            !guest
                .commands
                .borrow()
                .iter()
                .flatten()
                .any(|arg| arg == "stop")
        );
    }

    #[test]
    fn recovers_invocation_identity_after_an_ambiguous_start() {
        let held = status(INVOCATION);
        let guest = Guest::new(&[GENERATION, "present", &held, GENERATION]);
        let input = json!({"service":service()});
        assert_eq!(read(&guest, &input).unwrap()["invocation"], INVOCATION);
    }
}
