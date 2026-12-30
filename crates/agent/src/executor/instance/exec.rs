//! `instance.exec`: one bounded command in a restricted task Instance's container, through Incus's exec API.
//!
//! The container must hold Incus's own mark of a restricted guest ([`RESTRICTED`]), whatever the order says. The command
//! runs as `agent` with the environment a task check's command gets ([`agent_prefix`], [`RUNTIME_PATH`]) and travels over
//! standard input, so it is in no argument, log or error.
//!
//! Each command runs in a systemd scope of its own ([`scope`]). The order keeps the Instance until that scope has
//! stopped, so nothing the command started, in whatever session or as whatever user, runs beside the next order.
//! [`SUPERVISE`] reports from inside the container how the command ended: Incus's own timing says nothing about it.

use std::time::{Duration, Instant};

use orbit_agent::task_check::{RESOLVE, resolved};
use orbit_incus::{
    ExecFailure, Executed as Ran, InstanceQuery, InstanceRead, Local, LocalCommand, OutputCancel,
};
use orbit_proto::{
    ActionError,
    instance_exec::{Exec, Executed, KILL_AFTER_SECONDS, OUTPUT_BYTES, error_code, failed_step},
    rpc,
};
use serde_json::{Value, json};

use super::{
    Context, WORKSPACE, build_jobs,
    check::{agent_argv, agent_prefix, output_tail, runtime_profile},
    container_name,
    github::RESTRICTED,
    project_of,
};
use crate::executor::{cancellation, instance_lock};

/// How long the order waits for another order of the Instance. It never queues behind a long one: the Hub would report
/// it failed while it still came to run.
const LOCK_WAIT: Duration = Duration::from_secs(10);
/// How long resolving the working folder may take.
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(30);
/// How much of each output's end is redacted. The part before the answered tail goes with it, so a secret the read cuts
/// is not answered in part.
const WINDOW: usize = 2 * OUTPUT_BYTES;
/// How much of each output's end is read: the window and more than [`SUPERVISE`]'s report.
const READ: usize = WINDOW + 256;

/// How long Incus and the container get for each part.
#[derive(Clone, Copy)]
struct Waits {
    /// To connect an exec, before its command has its input.
    launch: Duration,
    /// Beside the command's own time, its kill included, before contact counts as lost.
    margin: Duration,
    /// To stop everything the command started.
    stop: Duration,
}

const WAITS: Waits = Waits {
    launch: Duration::from_secs(30),
    margin: Duration::from_secs(KILL_AFTER_SECONDS as u64 + 20),
    stop: Duration::from_secs(60),
};

/// Runs `$4` under `timeout`, for `$1` seconds and `$2` more after `SIGTERM`. `timeout` leads the command's process
/// group; what is left of it when `timeout` ends is killed, as `timeout` alone may kill only its own child. `SIGTERM`,
/// which `setpriv` has the kernel send when `runuser` is killed, ends the command as running out of time does.
///
/// Its last line on standard error is `$3`, the run's id, and how the command ended: `exit <status>` or `timeout`. A
/// command can end with `timeout`'s own statuses, so [`WATCH`]'s word that it ended by itself comes first. Without that
/// word 124 is the limit, and so is a kill once the time was up. Job control's own messages go nowhere.
const SUPERVISE: &str = r#"
set -m
exec 4>&2 2>/dev/null 5<> <(:)
now() { read -r up _ < /proc/uptime; echo "$((10#${up/./}))"; }
child= stopping=
trap 'stopping=1; [ -z "$child" ] || kill -TERM "$child"' TERM
begun=$(now)
/usr/bin/timeout --kill-after="$2" "$1" /bin/bash -c "$4" orbit-exec "${@:5}" <&0 &
child=$!
[ -z "$stopping" ] || kill -TERM "$child"
while :; do
  code=0
  wait "$child" || code=$?
  kill -0 "$child" || break
done
spent=$(($(now) - begun))
kill -KILL -- "-$child"
status= stopped=
read -r -t 0.2 -u 5 status stopped
if [ -n "$status" ] && [ -z "$stopped" ]; then
  end="exit $status"
elif [ "$code" = 124 ] || { [ "$code" = 137 ] && [ "$spent" -ge "$(($1 * 100))" ]; }; then
  end=timeout
else
  end="exit ${status:-$code}"
fi
printf '\n%s %s\n' "$3" "$end" >&4
exit "$code"
"#;

/// Runs `$1` and reports its status on descriptor 5, with `stopped` when `SIGTERM` came first. It outlives that signal, so
/// the command keeps the time `timeout` gives it to end.
const WATCH: &str = r#"
stopped=
trap 'stopped=stopped' TERM
code=0
/bin/bash -ec "$1" "$0" "${@:2}" 2>&4 4>&- 5>&- || code=$?
printf '%s %s\n' "$code" "$stopped" >&5
exit "$code"
"#;

/// Reads the runtime's login-shell file, `$1`, and exports the `PATH` a task check's command runs with: the same lines as
/// in [`super::check::LAUNCH`], which other tools read from its source.
const RUNTIME_PATH: &str = r#"  tools="/opt/orbit-runtime/bin:$HOME/.cargo/bin:$HOME/.bun/bin:$HOME/.local/bin"
  PATH="$tools:$PATH"
  if [[ -r "$1" ]]; then . "$1"; fi
  # Preserve managed tool precedence, even when the profile replaces PATH.
  IFS=: read -ra dirs <<< "$PATH:$tools"
  PATH=
  for dir in "${dirs[@]}"; do
    if [[ $dir == /* && :$PATH: != *":$dir:"* ]]; then PATH=${PATH:+$PATH:}$dir; fi
  done
  export PATH
"#;

/// Reads the whole command before it starts, so the command sees the end of its standard input. `$1` is the runtime's
/// login-shell file.
fn launch() -> String {
    format!(
        "IFS= read -r -d '' script || :\n{RUNTIME_PATH}exec /bin/bash -e /dev/fd/3 3< <(printf '%s' \"$script\")\n"
    )
}

fn failed(detail: &str) -> ActionError {
    ActionError::coded(error_code::FAILED, detail)
}

/// [`failed`] before the command was started.
fn nothing_ran(detail: &str) -> ActionError {
    failed(detail).with_step(failed_step::NOTHING_RAN)
}

/// [`failed`] while something of the command may still run.
fn may_still_run(detail: &str) -> ActionError {
    failed(detail).with_step(failed_step::STOP_UNCONFIRMED)
}

/// The systemd scope of the run `run`. It holds every process the command starts until each one ended.
fn scope(run: &str) -> String {
    format!("orbit-exec-{run}.scope")
}

/// The command's launch: as root into the run's scope, which stops with the grace the command's own limit gives, then
/// into `agent` and [`SUPERVISE`].
fn argv(run: &str, seconds: u32, profile: &str, jobs: u64) -> Vec<String> {
    let mut argv: Vec<String> = [
        "/usr/bin/systemd-run",
        "--scope",
        "--quiet",
        "--collect",
        "--expand-environment=no",
        "--description=Orbit instance.exec",
        &format!("--unit={}", scope(run)),
        &format!("--property=TimeoutStopSec={KILL_AFTER_SECONDS}"),
        "--",
    ]
    .map(str::to_owned)
    .into();
    argv.extend(agent_prefix(jobs));
    argv.extend(
        [
            "/usr/bin/setpriv",
            "--pdeathsig",
            "TERM",
            "/bin/bash",
            "-c",
            SUPERVISE,
            "orbit-exec",
            &seconds.to_string(),
            &KILL_AFTER_SECONDS.to_string(),
            run,
            WATCH,
            &launch(),
            profile,
        ]
        .map(str::to_owned),
    );
    argv
}

/// Stops the run's scope as root: `SIGTERM`, then `SIGKILL`. It returns once the scope is empty.
fn stop_argv(run: &str) -> Vec<String> {
    ["/usr/bin/systemctl", "stop", "--", &scope(run)]
        .map(str::to_owned)
        .into()
}

/// The container the command runs in, on the Incus behind `socket` (the node's own when absent).
struct Guest<'a> {
    socket: Option<&'a str>,
    project: &'a str,
    name: &'a str,
    profile: &'a str,
    waits: Waits,
}

impl Guest<'_> {
    fn local(&self) -> Local {
        self.socket.map_or_else(Local::default, Local::at)
    }

    /// Refuses a container that does not run or that Incus does not hold as a restricted guest. Answers the
    /// `CARGO_BUILD_JOBS` its limits give ([`build_jobs`]).
    fn admit(&self) -> Result<u64, ActionError> {
        let unreadable = |_| nothing_ran("Could not read the Instance's container; nothing ran.");
        let query = InstanceQuery {
            socket: self.socket.into(),
            devices: true,
            ..InstanceQuery::new(self.project, self.name, 30).map_err(unreadable)?
        };
        let InstanceRead::Present {
            status,
            config,
            devices: Some(effective),
            ..
        } = orbit_incus::instance_read(&query).map_err(unreadable)?
        else {
            return Err(nothing_ran("The Instance has no container on this node."));
        };
        if config.get(RESTRICTED).map(String::as_str) != Some("true") {
            return Err(ActionError::coded(
                error_code::RESTRICTED_REQUIRED,
                "Commands run only in a restricted task Instance.",
            ));
        }
        if status != "Running" {
            return Err(nothing_ran("The Instance's container is not running."));
        }
        build_jobs::from_config(&effective.expanded_config).map_err(|_| {
            nothing_ran("Could not read the memory and CPU limits of the Instance's container; nothing ran.")
        })
    }

    fn exec(
        &self,
        argv: &[String],
        cwd: &str,
        stdin: Option<&[u8]>,
        limit: Duration,
        cancel: &OutputCancel,
    ) -> Result<Ran, ExecFailure> {
        let command = LocalCommand {
            argv,
            uid: 0,
            gid: 0,
            cwd,
            stdin,
            max_output: READ,
        };
        self.local().exec_read_cancellable(
            self.project,
            self.name,
            &command,
            (self.waits.launch, limit),
            cancel,
            |reader| output_tail(reader, READ),
        )
    }

    /// `folder` with its links resolved, when it is still in the workspace.
    fn resolve(
        &self,
        folder: &str,
        jobs: u64,
        cancel: &OutputCancel,
    ) -> Result<String, ActionError> {
        let argv = agent_argv(jobs, RESOLVE, &["orbit-resolve", WORKSPACE, folder]);
        let ran = self
            .exec(&argv, "/", None, RESOLVE_TIMEOUT, cancel)
            .map_err(|_| nothing_ran("Could not reach the Instance; nothing ran."))?;
        Some(ran)
            .filter(|ran| ran.code == 0)
            .and_then(|ran| resolved(&ran.stdout))
            .filter(|(workspace, folder)| {
                folder == workspace || folder.starts_with(&format!("{workspace}/"))
            })
            .map(|(_, folder)| folder)
            .ok_or_else(|| {
                nothing_ran("The working folder is missing, cannot be entered, or lies outside the workspace; nothing ran.")
            })
    }

    /// Stops everything the run `run` started and answers whether that is certain. `operation` is its exec when that may
    /// not have ended: Incus could still start it, so only a stop after its end counts. A cancel does not cut this short.
    fn stop(&self, run: &str, operation: Option<&str>) -> bool {
        let deadline = Instant::now() + self.waits.stop;
        let argv = stop_argv(run);
        let mut ended = operation.is_none();
        loop {
            let stop = self.exec(&argv, "/", None, self.waits.stop, &OutputCancel::default());
            // 5: systemd holds no such scope, so nothing of it runs.
            let stopped = stop.is_ok_and(|ran| matches!(ran.code, 0 | 5));
            if ended && stopped {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            if !ended && let Some(operation) = operation {
                let wait = Instant::now() + Duration::from_secs(5).min(self.waits.stop);
                ended = self.local().exec_ended(operation, wait);
            }
            if !stopped {
                std::thread::sleep(Duration::from_millis(500).min(self.waits.stop));
            }
        }
    }

    /// Runs the order while it holds the Instance, and gives the Instance back once nothing of the command is left.
    fn run(&self, order: &Exec, cancel: &OutputCancel) -> Result<Executed, ActionError> {
        let folder = order
            .folder()
            .ok_or_else(|| nothing_ran("The working folder lies outside the workspace."))?;
        let _instance = instance_lock::hold_within(order.instance_id.unsigned_abs(), LOCK_WAIT)
            .ok_or_else(|| {
                ActionError::coded(
                    "operation.target_busy",
                    "Another order holds the Instance; nothing ran.",
                )
            })?;
        let or_cancelled = |error: ActionError| {
            if cancel.is_cancelled() {
                rpc::cancelled()
            } else {
                error
            }
        };
        let jobs = self.admit().map_err(or_cancelled)?;
        let folder = self.resolve(&folder, jobs, cancel).map_err(or_cancelled)?;
        if cancel.is_cancelled() {
            return Err(rpc::cancelled());
        }
        let run = uuid::Uuid::new_v4().simple().to_string();
        let argv = argv(&run, order.timeout_seconds, self.profile, jobs);
        let limit = Duration::from_secs(order.timeout_seconds.into());
        let started = Instant::now();
        let ran = self.exec(
            &argv,
            &folder,
            Some(order.command.as_bytes()),
            limit + self.waits.margin,
            cancel,
        );
        let elapsed = started.elapsed();
        let failure = match ran {
            Ok(ran) => {
                let gone = self.stop(&run, None);
                if let Some(end) = End::split(&ran.stderr, &run) {
                    return settle(&end, &ran.stdout, limit, elapsed, gone);
                }
                if !gone {
                    return Err(may_still_run(
                        "The command ended without a known status, and what it started may still run.",
                    ));
                }
                failed("The command ended without a known status; it may have run.")
                    .with_step(failed_step::STOPPED)
            }
            Err(ExecFailure {
                operation: None, ..
            }) => nothing_ran("Could not start the command in the Instance; nothing ran."),
            Err(ExecFailure {
                operation: Some(operation),
                ..
            }) => {
                // Not even a cancel is over before the command is.
                if !self.stop(&run, Some(&operation)) {
                    return Err(may_still_run(
                        "Contact with the command was lost; it may have run and may still run.",
                    ));
                }
                failed("Contact with the command was lost; it may have run and was stopped.")
                    .with_step(failed_step::STOPPED)
            }
        };
        Err(or_cancelled(failure))
    }
}

/// How the container says the command ended, and the command's own standard error before that.
struct End<'a> {
    /// Its exit status; `None` when its time was up.
    exit_code: Option<i32>,
    stderr: &'a [u8],
}

impl<'a> End<'a> {
    /// Splits [`SUPERVISE`]'s report from `raw`, the end of the exec's standard error. None when there is no report.
    fn split(raw: &'a [u8], run: &str) -> Option<Self> {
        let mark = format!("\n{run} ");
        let at = raw
            .windows(mark.len())
            .rposition(|part| part == mark.as_bytes())?;
        let report = raw[at + mark.len()..].split(|byte| *byte == b'\n').next()?;
        let exit_code = match std::str::from_utf8(report).ok()? {
            "timeout" => None,
            report => Some(report.strip_prefix("exit ")?.parse().ok()?),
        };
        Some(Self {
            exit_code,
            stderr: &raw[..at],
        })
    }
}

/// The answer for a command that ended as `end`. Unless everything it started is `gone`, that is a failure whatever the
/// command's own end, which stays in the failure's details: the next order could run beside what is left.
fn settle(
    end: &End<'_>,
    stdout: &[u8],
    limit: Duration,
    elapsed: Duration,
    gone: bool,
) -> Result<Executed, ActionError> {
    let (stdout, cut_out) = tail(stdout);
    let (stderr, cut_err) = tail(end.stderr);
    let executed = Executed {
        exit_code: end.exit_code,
        timed_out: end.exit_code.is_none(),
        stdout,
        stderr,
        truncated: cut_out || cut_err,
        duration_ms: u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
    };
    if !gone {
        let error = may_still_run(if executed.timed_out {
            "The command ran out of time, but it could not be confirmed stopped; processes it started may still run."
        } else {
            "The command ended, but processes it started could not be confirmed stopped and may still run."
        });
        return Err(error.with_details(json!(executed)));
    }
    if executed.timed_out {
        return Err(ActionError::coded(
            error_code::TIMEOUT,
            format_args!(
                "The command ran longer than {} seconds and was killed.",
                limit.as_secs()
            ),
        )
        .with_details(json!(executed)));
    }
    Ok(executed)
}

/// The redacted end of an output, at most [`OUTPUT_BYTES`], and whether the output held more than that before it was
/// redacted. `raw` holds the output's end, more than [`WINDOW`] of it when something before it is missing.
fn tail(raw: &[u8]) -> (String, bool) {
    let mut truncated = raw.len() > OUTPUT_BYTES;
    let mut kept = raw;
    if raw.len() > WINDOW {
        // The read may start inside a secret: skip to the next line, or the next word of a line longer than that.
        let head = &raw[..OUTPUT_BYTES];
        let start = head
            .iter()
            .position(|byte| *byte == b'\n')
            .or_else(|| head.iter().position(u8::is_ascii_whitespace))
            .map_or(0, |at| at + 1);
        kept = &raw[start..];
    }
    let mut text = orbit_redact::redact_credentials(&String::from_utf8_lossy(kept));
    while text.len() > OUTPUT_BYTES {
        truncated = true;
        let start = text.ceil_char_boundary(text.len() - OUTPUT_BYTES);
        // The cut can uncover a key the longer text hid.
        text = orbit_redact::redact_credentials(&text[start..]);
    }
    (text, truncated)
}

/// Runs the command of `params` ([`Exec`]) and answers [`Executed`].
///
/// # Errors
///
/// `validation.failed` for a request outside its bounds, `operation.target_busy` while another order holds the Instance,
/// `operation.cancelled` once nothing of a cancelled command is left, and the codes of [`error_code`].
pub(in crate::executor) fn run(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    // The parser's message could quote the request, whose command may hold a secret.
    let order: Exec = serde_json::from_value(params.clone())
        .map_err(|_| ActionError::coded("validation.failed", "invalid instance.exec params"))?;
    order.check().map_err(|invalid| {
        ActionError::coded(
            "validation.failed",
            format_args!("{} {}", invalid.field, invalid.rule),
        )
    })?;
    let id = order.instance_id.unsigned_abs();
    let project = project_of(&ctx.roles, id)?;
    let guest = Guest {
        socket: None,
        project: &project,
        name: &container_name(id),
        profile: &runtime_profile(&ctx.roles.prefix),
        waits: WAITS,
    };
    let signal = cancellation::signal().unwrap_or_default();
    guest.run(&order, &signal).map(|executed| json!(executed))
}

#[cfg(test)]
mod tests {
    use std::{
        io::Write as _,
        process::{Command, Stdio},
        sync::{Arc, Mutex},
    };

    use orbit_incus::fake::{ExecReply, Fake};

    use super::*;

    const SECRET: &str = "ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZ012345";

    /// Each test's own Instance id, as the agent holds one order per Instance.
    fn order(id: i64, command: &str) -> Exec {
        serde_json::from_value(json!({"instance_id": id, "command": command, "timeout_seconds": 5}))
            .unwrap()
    }

    /// The run's id in a launch.
    fn run_id(argv: &[String]) -> String {
        let unit = argv
            .iter()
            .find_map(|arg| arg.strip_prefix("--unit=orbit-exec-"));
        unit.unwrap().strip_suffix(".scope").unwrap().to_owned()
    }

    /// The reply of a launch whose command ended as `end` says.
    fn ended(argv: &[String], reply: &ExecReply, end: &str) -> ExecReply {
        let mut reply = reply.clone();
        reply
            .stderr
            .extend(format!("\n{} {end}\n", run_id(argv)).into_bytes());
        reply
    }

    /// A container with `config` whose folder resolves to `folder` and whose command exits by itself as `reply`, and the
    /// argvs it ran.
    fn guest(
        status: &str,
        config: &Value,
        folder: &'static str,
        reply: ExecReply,
    ) -> (Fake, Arc<Mutex<Vec<Vec<String>>>>) {
        let incus = Fake::new();
        incus.insert(
            "/1.0/instances/instance-7?project=orbit-instances",
            json!({
                "name": "instance-7", "status": status, "config": config,
                "expanded_config": {"limits.memory": "16GiB", "limits.cpu": "8"},
                "expanded_devices": {},
            }),
        );
        incus.insert(
            "/1.0/instances/instance-7/snapshots?project=orbit-instances",
            json!([]),
        );
        let ran = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&ran);
        incus.on_exec(move |_, argv| {
            seen.lock().unwrap().push(argv.to_vec());
            if argv.contains(&RESOLVE.to_owned()) {
                return ExecReply {
                    stdout: format!("{WORKSPACE}\n{folder}\n").into(),
                    ..ExecReply::default()
                };
            }
            if argv[0] == "/usr/bin/systemctl" {
                return ExecReply::default();
            }
            ended(argv, &reply, &format!("exit {}", reply.code))
        });
        (incus, ran)
    }

    fn restricted_guest() -> (Fake, Arc<Mutex<Vec<Vec<String>>>>) {
        let restricted = json!({RESTRICTED: "true"});
        guest("Running", &restricted, WORKSPACE, ExecReply::default())
    }

    fn run_in(incus: &Fake, order: &Exec) -> Result<Executed, ActionError> {
        run_with(incus, order, &OutputCancel::default())
    }

    fn run_with(
        incus: &Fake,
        order: &Exec,
        cancel: &OutputCancel,
    ) -> Result<Executed, ActionError> {
        Guest {
            socket: Some(&incus.socket()),
            project: "orbit-instances",
            name: "instance-7",
            profile: "/etc/profile.d/90-orbit-runtime.sh",
            waits: Waits {
                launch: Duration::from_secs(1),
                margin: Duration::ZERO,
                stop: Duration::from_secs(1),
            },
        }
        .run(order, cancel)
    }

    #[test]
    fn instance_exec_answers_a_nonzero_status_with_redacted_outputs_and_a_private_command() {
        let restricted = json!({RESTRICTED: "true"});
        let (incus, ran) = guest(
            "Running",
            &restricted,
            "/srv/workspace/app",
            ExecReply {
                code: 7,
                stdout: format!("{SECRET}\n[DB_PASSWORD] => synthetic\nkept").into(),
                stderr: b"API_SECRET=synthetic".to_vec(),
            },
        );
        let mut wanted = order(910_001, "echo synthetic-command; exit 7");
        wanted.cwd = Some("app".into());
        let done = run_in(&incus, &wanted).unwrap();
        assert_eq!(
            (done.exit_code, done.timed_out, done.truncated),
            (Some(7), false, false)
        );
        assert_eq!(done.stdout, "[REDACTED]\n[DB_PASSWORD] => [REDACTED]\nkept");
        assert_eq!(done.stderr, "API_SECRET=[REDACTED]");

        let ran = ran.lock().unwrap();
        let [_, argv, stop] = ran.as_slice() else {
            panic!("a folder read, a launch and a stop: {ran:?}");
        };
        assert_eq!(*stop, stop_argv(&run_id(argv)));
        assert_eq!(argv[0], "/usr/bin/systemd-run");
        let user = argv.iter().position(|arg| arg == "--").unwrap() + 1;
        assert_eq!(
            argv[user..user + 6],
            [
                "/usr/sbin/runuser",
                "-u",
                "agent",
                "--",
                "/usr/bin/env",
                "-i"
            ]
        );
        assert!(SUPERVISE.contains("/usr/bin/timeout --kill-after=\"$2\" \"$1\""));
        let limits = argv.iter().position(|arg| arg == SUPERVISE).unwrap() + 2;
        assert_eq!(argv[limits..limits + 2], ["5", "10"]);
        // The command is on standard input only.
        assert!(
            !ran.iter()
                .flatten()
                .any(|arg| arg.contains("synthetic-command"))
        );
        assert!(
            incus
                .exec_stdins()
                .iter()
                .any(|(_, _, stdin)| stdin == wanted.command.as_bytes())
        );
    }

    #[test]
    fn instance_exec_keeps_the_end_of_two_long_outputs() {
        let long = |end: &str| format!("{}{end}", "line\n".repeat(WINDOW)).into_bytes();
        let (incus, _) = guest(
            "Running",
            &json!({RESTRICTED: "true"}),
            WORKSPACE,
            ExecReply {
                code: 0,
                stdout: long("last out"),
                stderr: long("last err"),
            },
        );
        let done = run_in(&incus, &order(910_002, "true")).unwrap();
        assert_eq!((done.exit_code, done.truncated), (Some(0), true));
        for (text, end) in [(&done.stdout, "last out"), (&done.stderr, "last err")] {
            assert!(text.len() <= OUTPUT_BYTES && text.ends_with(end));
        }
    }

    #[test]
    fn instance_exec_runs_nothing_outside_a_running_restricted_container() {
        for (status, config, code) in [
            ("Running", json!({}), error_code::RESTRICTED_REQUIRED),
            (
                "Running",
                json!({RESTRICTED: "false"}),
                error_code::RESTRICTED_REQUIRED,
            ),
            ("Frozen", json!({RESTRICTED: "true"}), error_code::FAILED),
        ] {
            let (incus, ran) = guest(status, &config, WORKSPACE, ExecReply::default());
            assert_eq!(
                run_in(&incus, &order(910_003, "true")).unwrap_err().code(),
                code
            );
            assert!(ran.lock().unwrap().is_empty(), "{status} {config}");
        }
        let absent = run_in(&Fake::new(), &order(910_003, "true")).unwrap_err();
        assert_eq!(absent.code(), error_code::FAILED);
    }

    #[test]
    fn instance_exec_builds_with_the_jobs_the_containers_limits_give() {
        let (incus, ran) = restricted_guest();
        run_in(&incus, &order(910_020, "true")).unwrap();
        let commands: Vec<_> = ran.lock().unwrap().clone();
        let environments = commands
            .iter()
            .filter(|argv| argv.iter().any(|arg| arg == "/usr/sbin/runuser"))
            .inspect(|argv| assert!(argv.iter().any(|arg| arg == "CARGO_BUILD_JOBS=6")));
        assert_eq!(environments.count(), 2, "the folder and the command");

        let (incus, ran) = restricted_guest();
        incus.insert(
            "/1.0/instances/instance-7?project=orbit-instances",
            json!({
                "name": "instance-7", "status": "Running", "config": {RESTRICTED: "true"},
                "expanded_config": {"limits.cpu": "8"}, "expanded_devices": {},
            }),
        );
        let error = run_in(&incus, &order(910_021, "true")).unwrap_err();
        assert_eq!(error.code(), error_code::FAILED);
        assert!(ran.lock().unwrap().is_empty());
    }

    #[test]
    fn instance_exec_refuses_a_folder_that_links_out_of_the_workspace() {
        for outside in ["/etc", "/srv/workspace2"] {
            let (incus, ran) = guest(
                "Running",
                &json!({RESTRICTED: "true"}),
                outside,
                ExecReply::default(),
            );
            let mut linked = order(910_004, "true");
            linked.cwd = Some("link".into());
            assert_eq!(
                run_in(&incus, &linked).unwrap_err().code(),
                error_code::FAILED
            );
            assert_eq!(ran.lock().unwrap().len(), 1, "only the folder was read");
        }
    }

    /// The container's word decides, however long the host took to hear it: every reply here comes after the limit.
    #[test]
    fn instance_exec_takes_the_end_from_the_container_and_not_from_the_elapsed_time() {
        let (limit, late) = (Duration::from_secs(1), Duration::from_secs(9));
        let end = |report: &str| {
            let raw = format!("TOKEN=synthetic\nr1 {report}\n");
            let end = End::split(raw.as_bytes(), "r1").unwrap();
            settle(&end, b"[KEY] => synthetic", limit, late, true)
        };
        for code in [0, 7, 124, 137] {
            let done = end(&format!("exit {code}")).unwrap();
            assert_eq!((done.exit_code, done.timed_out), (Some(code), false));
            assert_eq!(done.stderr, "TOKEN=[REDACTED]");
        }
        let error = end("timeout").unwrap_err();
        assert_eq!(error.code(), error_code::TIMEOUT);
        let details: Executed = serde_json::from_value(error.details().unwrap().clone()).unwrap();
        assert_eq!((details.exit_code, details.timed_out), (None, true));
        assert_eq!(
            (details.stdout.as_str(), details.stderr.as_str()),
            ("[KEY] => [REDACTED]", "TOKEN=[REDACTED]")
        );
        for unreported in ["", "\nr2 exit 0\n", "\nr1 exit x\n", "\nr1 gone\n"] {
            assert!(
                End::split(unreported.as_bytes(), "r1").is_none(),
                "{unreported}"
            );
        }
    }

    #[test]
    fn instance_exec_without_a_report_is_no_known_status() {
        let (incus, ran) = restricted_guest();
        incus.on_exec(move |_, argv| {
            ran.lock().unwrap().push(argv.to_vec());
            ExecReply {
                stdout: format!("{WORKSPACE}\n{WORKSPACE}\n").into(),
                ..ExecReply::default()
            }
        });
        let error = run_in(&incus, &order(910_005, "true")).unwrap_err();
        assert_eq!(error.code(), error_code::FAILED);
        assert!(error.message().contains("it may have run"), "{error}");
    }

    /// Incus never connects the command, which therefore never gets its input.
    #[test]
    fn instance_exec_a_stalled_handshake_is_a_failed_launch_and_no_timeout() {
        let (incus, ran) = restricted_guest();
        incus.mute_next_exec("/usr/bin/systemd-run");
        let error = run_in(&incus, &order(910_006, "synthetic-command")).unwrap_err();
        assert_eq!(error.code(), error_code::FAILED);
        assert!(error.message().contains("nothing ran"), "{error}");
        assert!(error.details().is_none());
        assert_eq!(ran.lock().unwrap().len(), 2, "there is nothing to stop");
        assert!(
            !incus
                .exec_stdins()
                .iter()
                .any(|(_, _, stdin)| stdin == b"synthetic-command")
        );
    }

    /// The container reports how the command ended, but its scope does not stop: a success or a timeout would free the
    /// Instance for the next order as if nothing were left.
    #[test]
    fn instance_exec_with_a_report_fails_while_its_scope_may_still_run() {
        for (report, exit_code) in [("exit 0", Some(0)), ("exit 7", Some(7)), ("timeout", None)] {
            for stop in [1, 0, 5] {
                let (incus, _) = restricted_guest();
                incus.on_exec(move |_, argv| match argv[0].as_str() {
                    "/usr/bin/systemctl" => ExecReply {
                        code: stop,
                        ..ExecReply::default()
                    },
                    "/usr/bin/systemd-run" => {
                        let reply = ExecReply {
                            stdout: b"API_SECRET=synthetic".to_vec(),
                            ..ExecReply::default()
                        };
                        ended(argv, &reply, report)
                    }
                    _ => ExecReply {
                        stdout: format!("{WORKSPACE}\n{WORKSPACE}\n").into(),
                        ..ExecReply::default()
                    },
                });
                let done = run_in(&incus, &order(910_010, "true"));
                let at = format!("{report}, stop {stop}: {done:?}");
                let executed = match done {
                    // Confirmed: the exact status, or the timeout.
                    Ok(executed) => {
                        assert!(stop != 1 && exit_code.is_some(), "{at}");
                        executed
                    }
                    Err(error) => {
                        let unconfirmed = stop == 1;
                        let code = if unconfirmed {
                            error_code::FAILED
                        } else {
                            error_code::TIMEOUT
                        };
                        assert_eq!(error.code(), code, "{at}");
                        assert_eq!(error.message().contains("may still run"), unconfirmed);
                        serde_json::from_value(error.details().unwrap().clone()).unwrap()
                    }
                };
                assert_eq!(executed.exit_code, exit_code, "{at}");
                assert_eq!(executed.timed_out, exit_code.is_none(), "{at}");
                assert_eq!(executed.stdout, "API_SECRET=[REDACTED]");
            }
        }
    }

    /// The command got its input and Incus never says how it ended, nor that it did.
    #[test]
    fn instance_exec_lost_contact_is_an_unknown_outcome_and_no_timeout() {
        let (incus, ran) = restricted_guest();
        incus.timeout_next_exec("/usr/bin/systemd-run");
        let mut wanted = order(910_007, "true");
        wanted.timeout_seconds = 1;
        let error = run_in(&incus, &wanted).unwrap_err();
        assert_eq!(error.code(), error_code::FAILED);
        assert!(error.message().contains("may still run"), "{error}");
        assert_eq!(ran.lock().unwrap().last().unwrap()[0], "/usr/bin/systemctl");
    }

    /// A cancel is answered, and the Instance free, only after the command's scope has stopped.
    #[test]
    fn instance_exec_cancel_holds_the_instance_until_the_command_is_gone() {
        const ID: u64 = 910_008;
        let (incus, _) = restricted_guest();
        let cancel = Arc::new(OutputCancel::default());
        let stops = Arc::new(Mutex::new(Vec::new()));
        let (signal, seen) = (Arc::clone(&cancel), Arc::clone(&stops));
        incus.on_exec(move |_, argv| {
            match argv[0].as_str() {
                // The cancel arrives while the command runs.
                "/usr/bin/systemd-run" => signal.cancel(),
                "/usr/bin/systemctl" => {
                    // A command that ignores SIGTERM takes its grace.
                    std::thread::sleep(Duration::from_millis(200));
                    let held = instance_lock::try_hold(ID).is_none();
                    seen.lock().unwrap().push((argv.to_vec(), held));
                }
                _ => {}
            }
            ExecReply {
                stdout: format!("{WORKSPACE}\n{WORKSPACE}\n").into(),
                ..ExecReply::default()
            }
        });
        let wanted = order(i64::try_from(ID).unwrap(), "trap '' TERM; sleep 60");
        let error = run_with(&incus, &wanted, &cancel).unwrap_err();
        assert_eq!(error.code(), rpc::CANCELLED);
        let stops = stops.lock().unwrap();
        // The last stop came after the exec itself had ended.
        assert!(
            stops.len() >= 2 && stops.iter().all(|(_, held)| *held),
            "{stops:?}"
        );
        assert!(instance_lock::try_hold(ID).is_some());
    }

    /// A cancel whose command cannot be stopped is no finished cancel.
    #[test]
    fn instance_exec_cancel_that_cannot_stop_the_command_says_so() {
        let (incus, _) = restricted_guest();
        let cancel = Arc::new(OutputCancel::default());
        let signal = Arc::clone(&cancel);
        incus.on_exec(move |_, argv| {
            if argv[0] == "/usr/bin/systemd-run" {
                signal.cancel();
            }
            ExecReply {
                code: i64::from(argv[0] == "/usr/bin/systemctl"),
                stdout: format!("{WORKSPACE}\n{WORKSPACE}\n").into(),
                stderr: Vec::new(),
            }
        });
        let error = run_with(&incus, &order(910_009, "true"), &cancel).unwrap_err();
        assert_eq!(error.code(), error_code::FAILED);
        assert!(error.message().contains("may still run"), "{error}");
    }

    #[test]
    fn instance_exec_tails_are_bounded_and_never_answer_part_of_a_cut_secret() {
        assert_eq!(tail(b"all"), ("all".into(), false));
        let fits = vec![b'x'; OUTPUT_BYTES];
        assert_eq!(
            tail(&fits),
            (String::from_utf8(fits.clone()).unwrap(), false)
        );

        // More than the tail but all of it read.
        let (text, truncated) = tail(&[b"start".as_slice(), &fits].concat());
        assert_eq!((text.len(), truncated), (OUTPUT_BYTES, true));

        // Redaction shrinks the output to less than the tail, which held more all the same.
        let line = format!("API_SECRET={}\n", "s".repeat(90));
        let (text, truncated) = tail(line.repeat(400).as_bytes());
        assert!(truncated && text.len() < OUTPUT_BYTES && !text.contains("sss"));
        // The exact limit is no overflow, also when it shrinks.
        let exact = &line.repeat(400).into_bytes()[..OUTPUT_BYTES];
        assert!(!tail(exact).1);

        // The read starts inside a token, and redaction shrinks the rest to less than the tail.
        let line = format!("API_SECRET={}\n", "s".repeat(1000));
        let mut raw = format!("{}\n", &SECRET[4..]).into_bytes();
        while raw.len() <= WINDOW {
            raw.extend_from_slice(line.as_bytes());
        }
        raw.truncate(WINDOW + 1);
        let (text, truncated) = tail(&raw);
        assert!(truncated && text.len() <= OUTPUT_BYTES);
        assert!(
            !text.contains(&SECRET[4..]) && !text.contains("sss"),
            "{text}"
        );

        // A multi-byte character at the cut stays whole.
        let (text, _) = tail("é".repeat(OUTPUT_BYTES).as_bytes());
        assert!(text.len() <= OUTPUT_BYTES && text.chars().all(|c| c == 'é'));
    }

    /// Runs the order's argv here as the container would after `runuser` and `env`, from `setpriv`.
    fn supervised(seconds: u32, command: &str) -> std::process::Child {
        let argv = argv("r1", seconds, "/nonexistent/runtime.sh", 2);
        let from = argv
            .iter()
            .position(|arg| arg == "/usr/bin/setpriv")
            .unwrap();
        spawn(&argv[from..], command)
    }

    fn spawn(argv: &[String], command: &str) -> std::process::Child {
        let mut child = Command::new(&argv[0])
            .args(&argv[1..])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(command.as_bytes()).unwrap();
        child
    }

    /// How a supervised command ended, with its outputs.
    fn end_of(child: std::process::Child) -> (Option<i32>, String, String) {
        let done = child.wait_with_output().unwrap();
        let end = End::split(&done.stderr, "r1").expect("a report");
        let text = |raw: &[u8]| String::from_utf8(raw.to_vec()).unwrap();
        (end.exit_code, text(&done.stdout), text(end.stderr))
    }

    #[test]
    fn instance_exec_runs_with_the_path_of_a_task_check() {
        assert!(super::super::check::LAUNCH.contains(RUNTIME_PATH));
    }

    #[test]
    fn instance_exec_launcher_keeps_the_outputs_apart_and_ends_stragglers() {
        let started = Instant::now();
        let done = end_of(supervised(
            30,
            "echo out\necho err >&2\nif read -r _; then echo stdin; fi\nsleep 60 &\nexit 7",
        ));
        // The straggler holds both outputs open, so their end shows it is gone.
        assert!(started.elapsed() < Duration::from_secs(20));
        assert_eq!(done, (Some(7), "out\n".into(), "err\n".into()));
    }

    #[test]
    fn instance_exec_launcher_reports_the_limit_apart_from_the_commands_own_status() {
        for (command, code) in [
            ("exit 124", 124),
            ("exit 137", 137),
            ("kill -KILL $$", 137),
            ("exit 0", 0),
        ] {
            assert_eq!(end_of(supervised(30, command)).0, Some(code), "{command}");
        }
        // Also for a command that uses the time to end that SIGTERM leaves it.
        for command in [
            "echo begun; sleep 60",
            "trap 'sleep 0.3; echo cleaned; exit 0' TERM; echo begun; sleep 60 & wait",
        ] {
            let (code, stdout, _) = end_of(supervised(1, command));
            assert_eq!(code, None, "{command}");
            assert!(stdout.starts_with("begun\n"));
            assert_eq!(stdout.contains("cleaned"), command.contains("cleaned"));
        }
    }

    #[test]
    fn instance_exec_launcher_ends_with_its_parent() {
        // What the kernel sends once `runuser` is gone.
        let ended = supervised(30, "echo begun; sleep 60");
        std::thread::sleep(Duration::from_millis(500));
        let started = Instant::now();
        // SAFETY: signals this test's own child, which has not been waited for.
        unsafe { libc::kill(i32::try_from(ended.id()).unwrap(), libc::SIGTERM) };
        let _ = ended.wait_with_output().unwrap();
        assert!(started.elapsed() < Duration::from_secs(20));
    }

    /// The whole launch and stop as the container runs them. After the stop, nothing the command started writes any more,
    /// whether it ignores `SIGTERM`, left the session or runs as root.
    #[test]
    #[ignore = "needs passwordless sudo, a systemd machine and the user agent"]
    fn instance_exec_scope_stops_everything_a_cancelled_command_started() {
        std::thread::scope(|cases| {
            for wrap in [
                (|writer| writer) as fn(String) -> String,
                |writer| format!("setsid bash -c \"{writer}\" & wait"),
                |writer| format!("sudo -n bash -c \"{writer}\""),
            ] {
                cases.spawn(move || stops_after_a_cancel(wrap));
            }
        });
    }

    /// Runs a writer that ignores `SIGTERM` inside `wrap`, cancels it and shows that it stopped.
    fn stops_after_a_cancel(wrap: fn(String) -> String) {
        let sudo = |argv: Vec<String>| [vec!["/usr/bin/sudo".into(), "-n".into()], argv].concat();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("written");
        std::fs::write(&file, "").unwrap();
        for path in [dir.path(), &file] {
            let mode = std::os::unix::fs::PermissionsExt::from_mode(0o777);
            std::fs::set_permissions(path, mode).unwrap();
        }
        let command = wrap(format!(
            "trap '' TERM; while :; do echo x >> '{}'; sleep 0.05; done",
            file.display()
        ));
        let size = || std::fs::metadata(&file).unwrap().len();
        let run = uuid::Uuid::new_v4().simple().to_string();
        let mut child = spawn(
            &sudo(argv(&run, 60, "/nonexistent/runtime.sh", 2)),
            &command,
        );
        std::thread::sleep(Duration::from_secs(2));
        assert!(size() > 0, "{command} never wrote");
        // As Incus does for a cancel: only its own child is killed, which is `runuser`.
        let killed = Command::new("/usr/bin/sudo")
            .args(["-n", "/usr/bin/pkill", "-KILL", "-f"])
            .arg(format!("^/usr/sbin/runuser .* {run} "))
            .status()
            .unwrap();
        assert!(killed.success());
        let stop = sudo(stop_argv(&run));
        let stopped = Command::new(&stop[0]).args(&stop[1..]).status().unwrap();
        assert!(matches!(stopped.code(), Some(0 | 5)), "{stopped}");
        let at_stop = size();
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(size(), at_stop, "{command} still writes");
        let _ = child.wait();
    }
}
