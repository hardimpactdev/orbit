//! `instance.exec`: one bounded command in a restricted task Instance's container, through Incus's exec API.
//!
//! The container must hold Incus's own mark of a restricted guest ([`RESTRICTED`]), whatever the order says. The command
//! runs as `agent` with the environment a task check's command gets ([`agent_prefix`], [`runtime_path`]) and travels over
//! standard input, so it is in no argument, log or error. [`SUPERVISE`] ends it inside the container when its time is
//! up or when Incus ends the exec, so a cancelled order leaves nothing running.

use std::time::{Duration, Instant};

use orbit_agent::task_check::{RESOLVE, resolved};
use orbit_incus::{
    Executed as Ran, InstanceQuery, InstanceRead, Local, LocalCommand, OutputCancel,
};
use orbit_proto::{
    ActionError,
    instance_exec::{Exec, Executed, KILL_AFTER_SECONDS, OUTPUT_BYTES, error_code},
};
use serde_json::{Value, json};

use super::{
    Context, WORKSPACE,
    check::{agent_argv, agent_prefix, output_tail, runtime_path, runtime_profile},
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
/// What Incus gets beside the command's own time and its kill, before it ends the exec itself.
const EXEC_MARGIN: Duration = Duration::from_secs(20);
/// How much of each output's end is read. The part before the answered tail is redacted with it, so a secret the read
/// cuts is not answered in part.
const WINDOW: usize = 2 * OUTPUT_BYTES;

/// Runs `$3` under `timeout`, for `$1` seconds and `$2` more after `SIGTERM`, and ends with its status. `timeout` leads
/// the command's process group; what is left of that group when `timeout` ends is killed, as `timeout` alone may kill
/// only its own child. `SIGTERM`, which `setpriv` has the kernel send when `runuser` is killed, ends the command as
/// running out of time does. Job control's own messages stay out of the command's standard error.
const SUPERVISE: &str = r#"
set -m
exec 4>&2 2>/dev/null
child= stopping=
trap 'stopping=1; [ -z "$child" ] || kill -TERM "$child"' TERM
/usr/bin/timeout --kill-after="$2" "$1" /bin/bash -ec "$3" "${@:4}" <&0 2>&4 4>&- &
child=$!
exec 4>&-
[ -z "$stopping" ] || kill -TERM "$child"
while :; do
  code=0
  wait "$child" || code=$?
  kill -0 "$child" || break
done
kill -KILL -- "-$child"
exit "$code"
"#;

/// Reads the whole command before it starts, so the command sees the end of its standard input. `$1` is the runtime's
/// login-shell file.
const LAUNCH: &str = concat!(
    "\nIFS= read -r -d '' script || :\n",
    runtime_path!(),
    "exec /bin/bash -e /dev/fd/3 3< <(printf '%s' \"$script\")\n"
);

fn failed(detail: &str) -> ActionError {
    ActionError::coded(error_code::FAILED, detail)
}

fn argv(seconds: u32, profile: &str) -> Vec<String> {
    let mut argv = agent_prefix();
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
            LAUNCH,
            "orbit-exec",
            profile,
        ]
        .map(str::to_owned),
    );
    argv
}

/// The container the command runs in, on the Incus behind `socket` (the node's own when absent).
struct Guest<'a> {
    socket: Option<&'a str>,
    project: &'a str,
    name: &'a str,
    profile: &'a str,
}

impl Guest<'_> {
    fn local(&self) -> Local {
        self.socket.map_or_else(Local::default, Local::at)
    }

    /// Refuses a container that does not run or that Incus does not hold as a restricted guest.
    fn admit(&self) -> Result<(), ActionError> {
        let unreadable = |_| failed("Could not read the Instance's container; nothing ran.");
        let query = InstanceQuery {
            socket: self.socket.into(),
            ..InstanceQuery::new(self.project, self.name, 30).map_err(unreadable)?
        };
        let InstanceRead::Present { status, config, .. } =
            orbit_incus::instance_read(&query).map_err(unreadable)?
        else {
            return Err(failed("The Instance has no container on this node."));
        };
        if config.get(RESTRICTED).map(String::as_str) != Some("true") {
            return Err(ActionError::coded(
                error_code::RESTRICTED_REQUIRED,
                "Commands run only in a restricted task Instance.",
            ));
        }
        if status != "Running" {
            return Err(failed("The Instance's container is not running."));
        }
        Ok(())
    }

    fn exec(
        &self,
        argv: &[String],
        cwd: &str,
        stdin: Option<&[u8]>,
        timeout: Duration,
        cancel: &OutputCancel,
    ) -> Result<Ran, orbit_incus::Failure> {
        // One byte over the window tells an output that was cut from one that just fits.
        let command = LocalCommand {
            argv,
            uid: 0,
            gid: 0,
            cwd,
            stdin,
            max_output: WINDOW + 1,
        };
        self.local().exec_read_cancellable(
            self.project,
            self.name,
            &command,
            Instant::now() + timeout,
            cancel,
            |reader| output_tail(reader, WINDOW + 1),
        )
    }

    /// `folder` with its links resolved, when it is still in the workspace.
    fn resolve(&self, folder: &str, cancel: &OutputCancel) -> Result<String, ActionError> {
        let argv = agent_argv(RESOLVE, &["orbit-resolve", WORKSPACE, folder]);
        let ran = self
            .exec(&argv, "/", None, RESOLVE_TIMEOUT, cancel)
            .map_err(|_| failed("Could not reach the Instance; nothing ran."))?;
        Some(ran)
            .filter(|ran| ran.code == 0)
            .and_then(|ran| resolved(&ran.stdout))
            .filter(|(workspace, folder)| {
                folder == workspace || folder.starts_with(&format!("{workspace}/"))
            })
            .map(|(_, folder)| folder)
            .ok_or_else(|| {
                failed("The working folder is missing, cannot be entered, or lies outside the workspace; nothing ran.")
            })
    }

    fn run(&self, order: &Exec, cancel: &OutputCancel) -> Result<Executed, ActionError> {
        let folder = order
            .folder()
            .ok_or_else(|| failed("The working folder lies outside the workspace."))?;
        self.admit()?;
        let folder = self.resolve(&folder, cancel)?;
        let argv = argv(order.timeout_seconds, self.profile);
        let limit = Duration::from_secs(order.timeout_seconds.into());
        let backstop = limit + Duration::from_secs(KILL_AFTER_SECONDS.into()) + EXEC_MARGIN;
        let started = Instant::now();
        let ran = self.exec(
            &argv,
            &folder,
            Some(order.command.as_bytes()),
            backstop,
            cancel,
        );
        let elapsed = started.elapsed();
        settle(
            ran.map(|ran| (ran.code, ran.stdout, ran.stderr)),
            limit,
            elapsed,
        )
    }
}

/// How the command ended after `elapsed`, from its exec's status, standard output and standard error.
fn settle(
    ran: Result<(i64, Vec<u8>, Vec<u8>), orbit_incus::Failure>,
    limit: Duration,
    elapsed: Duration,
) -> Result<Executed, ActionError> {
    let duration_ms = u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
    let timed_out = |stdout, stderr, truncated| {
        let executed = Executed {
            exit_code: None,
            timed_out: true,
            stdout,
            stderr,
            truncated,
            duration_ms,
        };
        Err(ActionError::coded(
            error_code::TIMEOUT,
            format_args!(
                "The command ran longer than {} seconds and was killed.",
                limit.as_secs()
            ),
        )
        .with_details(json!(executed)))
    };
    match ran {
        Ok((code, stdout, stderr)) => {
            let (stdout, cut_out) = tail(&stdout);
            let (stderr, cut_err) = tail(&stderr);
            let truncated = cut_out || cut_err;
            // `timeout`'s own statuses, which a command can also end with: only one that used up its time was stopped.
            if matches!(code, 124 | 137) && elapsed >= limit {
                return timed_out(stdout, stderr, truncated);
            }
            let exit_code = i32::try_from(code)
                .map_err(|_| failed("The command ended without a known exit status."))?;
            Ok(Executed {
                exit_code: Some(exit_code),
                timed_out: false,
                stdout,
                stderr,
                truncated,
                duration_ms,
            })
        }
        // Incus ended the exec, and its outputs went with it.
        Err(failure) if failure.code == orbit_incus::OPERATION_TIMEOUT => {
            timed_out(String::new(), String::new(), true)
        }
        Err(_) => Err(failed(
            "The connection to the command was lost; it may have run.",
        )),
    }
}

/// The redacted end of an output, at most [`OUTPUT_BYTES`], and whether anything before it was dropped. `raw` holds the
/// output's last [`WINDOW`] bytes and one more when there were more.
fn tail(raw: &[u8]) -> (String, bool) {
    let mut truncated = raw.len() > WINDOW;
    let mut kept = raw;
    if truncated {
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
/// `operation.cancelled`, and the codes of [`error_code`].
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
    let _instance = instance_lock::hold_within(id, LOCK_WAIT).ok_or_else(|| {
        ActionError::coded(
            "operation.target_busy",
            "Another order holds the Instance; nothing ran.",
        )
    })?;
    cancellation::checkpoint()?;
    let project = project_of(&ctx.roles, id)?;
    let guest = Guest {
        socket: None,
        project: &project,
        name: &container_name(id),
        profile: &runtime_profile(&ctx.roles.prefix),
    };
    let signal = cancellation::signal().unwrap_or_default();
    let done = guest.run(&order, &signal);
    if done.is_err() {
        // A command that ended before the signal keeps its answer.
        cancellation::checkpoint()?;
    }
    done.map(|executed| json!(executed))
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

    fn order(command: &str) -> Exec {
        serde_json::from_value(json!({"instance_id": 7, "command": command, "timeout_seconds": 5}))
            .unwrap()
    }

    /// A container with `config` whose folder resolves to `folder` and whose command ends as `reply`, and the argvs it ran.
    fn guest(
        status: &str,
        config: &Value,
        folder: &'static str,
        reply: ExecReply,
    ) -> (Fake, Arc<Mutex<Vec<Vec<String>>>>) {
        let incus = Fake::new();
        incus.insert(
            "/1.0/instances/instance-7?project=orbit-instances",
            json!({"name": "instance-7", "status": status, "config": config}),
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
            reply.clone()
        });
        (incus, ran)
    }

    fn run_in(incus: &Fake, order: &Exec) -> Result<Executed, ActionError> {
        Guest {
            socket: Some(&incus.socket()),
            project: "orbit-instances",
            name: "instance-7",
            profile: "/etc/profile.d/90-orbit-runtime.sh",
        }
        .run(order, &OutputCancel::default())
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
        let mut wanted = order("echo synthetic-command; exit 7");
        wanted.cwd = Some("app".into());
        let done = run_in(&incus, &wanted).unwrap();
        assert_eq!(
            (done.exit_code, done.timed_out, done.truncated),
            (Some(7), false, false)
        );
        assert_eq!(done.stdout, "[REDACTED]\n[DB_PASSWORD] => [REDACTED]\nkept");
        assert_eq!(done.stderr, "API_SECRET=[REDACTED]");

        let ran = ran.lock().unwrap();
        let argv = ran.last().unwrap();
        assert_eq!(
            argv[..6],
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
        let done = run_in(&incus, &order("true")).unwrap();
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
            assert_eq!(run_in(&incus, &order("true")).unwrap_err().code(), code);
            assert!(ran.lock().unwrap().is_empty(), "{status} {config}");
        }
        let absent = run_in(&Fake::new(), &order("true")).unwrap_err();
        assert_eq!(absent.code(), error_code::FAILED);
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
            let mut linked = order("true");
            linked.cwd = Some("link".into());
            assert_eq!(
                run_in(&incus, &linked).unwrap_err().code(),
                error_code::FAILED
            );
            assert_eq!(ran.lock().unwrap().len(), 1, "only the folder was read");
        }
    }

    #[test]
    fn instance_exec_tells_a_timeout_from_the_same_status_of_the_command() {
        let ran = |code| Ok((code, b"TOKEN=synthetic".to_vec(), Vec::new()));
        let limit = Duration::from_secs(5);
        let (short, long) = (Duration::from_secs(4), Duration::from_millis(5100));
        for code in [124, 137] {
            assert_eq!(
                settle(ran(code), limit, short).unwrap().exit_code,
                i32::try_from(code).ok()
            );
            let error = settle(ran(code), limit, long).unwrap_err();
            assert_eq!(error.code(), error_code::TIMEOUT);
            let details: Executed =
                serde_json::from_value(error.details().unwrap().clone()).unwrap();
            assert_eq!((details.exit_code, details.timed_out), (None, true));
            assert_eq!(details.stdout, "TOKEN=[REDACTED]");
        }
        assert_eq!(settle(ran(0), limit, long).unwrap().exit_code, Some(0));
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
        let argv = argv(seconds, "/nonexistent/runtime.sh");
        let from = argv
            .iter()
            .position(|arg| arg == "/usr/bin/setpriv")
            .unwrap();
        let mut child = Command::new(&argv[from])
            .args(&argv[from + 1..])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(command.as_bytes()).unwrap();
        child
    }

    #[test]
    fn instance_exec_launcher_keeps_the_outputs_apart_and_ends_stragglers() {
        let started = Instant::now();
        let done = supervised(
            30,
            "echo out\necho err >&2\nif read -r _; then echo stdin; fi\nsleep 60 &\nexit 7",
        )
        .wait_with_output()
        .unwrap();
        // The straggler holds both outputs open, so their end shows it is gone.
        assert!(started.elapsed() < Duration::from_secs(20));
        assert_eq!(done.status.code(), Some(7));
        assert_eq!(
            (done.stdout, done.stderr),
            (b"out\n".to_vec(), b"err\n".to_vec())
        );
    }

    #[test]
    fn instance_exec_launcher_stops_a_command_at_its_limit_and_when_its_parent_ends() {
        let timed = supervised(1, "echo begun; sleep 60")
            .wait_with_output()
            .unwrap();
        assert_eq!(timed.status.code(), Some(124));
        assert_eq!(timed.stdout, b"begun\n");

        // What the kernel sends once `runuser` is gone.
        let ended = supervised(30, "echo begun; sleep 60");
        std::thread::sleep(Duration::from_millis(500));
        let started = Instant::now();
        // SAFETY: signals this test's own child, which has not been waited for.
        unsafe { libc::kill(i32::try_from(ended.id()).unwrap(), libc::SIGTERM) };
        let ended = ended.wait_with_output().unwrap();
        assert!(started.elapsed() < Duration::from_secs(20));
        assert_ne!(ended.status.code(), Some(0));
    }
}
