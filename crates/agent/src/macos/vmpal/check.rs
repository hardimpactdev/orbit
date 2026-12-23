//! `instance.check`: Project and objective commands, run in the task clone with `vmpal exec --cwd`, as the stages of
//! [`task_check::check`], the same as the Linux executor (`executor/instance/check.rs`).
//!
//! Each step is its own `vmpal exec` in the guest account: the folders' physical paths, a hardened Git status of the
//! checkout before and after ([`orbit_git::HardenedGit`]: the guest's own Git configuration cannot run a program or hide
//! a change behind `core.excludesFile`), the merge round's ancestry, and the command. VMPal answers 124 for its own
//! timeout and 125 when it cannot run a command, which a command could answer too, so the command's launcher always
//! exits 0 and reports the command's status on its standard error, the command's own output going to standard output:
//! any other exit is VMPal's or the launcher's, an error rather than a verdict. VMPal's `exec` has no standard input, so
//! the command is one more argument of the launcher.

use std::time::{Duration, Instant};

use orbit_agent::task_check::{self, Checkout, Steps};
use orbit_proto::ActionError;
use orbit_proto::instance_check::{Check, Commit, MergeRound};
use serde_json::{Value, json};

use super::git::parse;
use super::guest::{GUEST_WORKSPACE, GuestVm, SCRIPT_TIMEOUT, in_workspace};
use super::lifecycle::{CmdOutput, Host};

/// The checkout's state in one Git call: `HEAD`, its branch, and every changed and untracked path, with no ignore file but
/// the repository's own and every submodule change counted.
const STATUS_BODY: &str = r#"
orbit_git -c core.excludesFile=/dev/null status --porcelain=v2 --branch -z --untracked-files=all --ignore-submodules=none --no-renames
"#;

/// Git with the arguments, answering only its exit status: 3 when it wrote anything to standard error, which it does
/// not for a clean `merge-base --is-ancestor` or `cat-file -e` answer.
const QUIET_GIT_BODY: &str = r#"
rc=0
err=$(orbit_git "$@" 2>&1 >/dev/null) || rc=$?
if [[ -n "$err" ]]; then
  exit 3
fi
exit "$rc"
"#;

/// `$1` is the resolved folder and `$2` the command. The command's combined output goes to a private file
/// whose last 16 KiB the launcher prints, so a command that closes or floods its output cannot hide the status; the
/// command's status goes to standard error, and the launcher exits 0. The command's `PATH` adds the guest account's tool
/// folders and Homebrew's, as the host's user `PATH` does.
const RUN_BODY: &str = r#"
cd -- "$1"
log=$(/usr/bin/mktemp "${TMPDIR:-/tmp}/orbit-check.XXXXXX")
trap '/bin/rm -f -- "$log"' EXIT
code=0
(
  home=${HOME:-$(cd ~ && pwd)}
  PATH="$home/.vite-plus/bin:$home/.local/bin:$home/.cargo/bin:$home/.bun/bin:/opt/homebrew/bin:/opt/homebrew/sbin:${PATH:-/usr/bin:/bin:/usr/sbin:/sbin}"
  export PATH
  exec /bin/bash -e -c "$2"
) >"$log" 2>&1 || code=$?
/usr/bin/tail -c 16384 "$log"
printf '%s\n' "$code" >&2
"#;

fn exec_failed() -> ActionError {
    ActionError::coded(
        "instance.exec_failed",
        "Could not run the task check in the Instance.",
    )
}

/// An error for a step VMPal could not run to a guest answer: its own timeout (124), its failure to run the command
/// (125), or no status.
fn vmpal_failed(step: &'static str, output: &CmdOutput) -> Option<ActionError> {
    let code = match output.code {
        Some(124) => "124",
        Some(125) => "125",
        None => "none",
        _ => return None,
    };
    tracing::warn!(
        %step, %code, stderr = %orbit_redact::redact_tail(&output.stderr, 3),
        "VMPal could not run the check step"
    );
    Some(ActionError::coded(
        "instance.exec_failed",
        "VMPal timed out or could not run the task check in the Instance.",
    ))
}

fn read_failed() -> ActionError {
    ActionError::coded("git.read_failed", "Could not read the task checkout.")
}

/// The checkout [`STATUS_BODY`] printed: porcelain v2 records, each ended by NUL.
fn checkout(status: &str) -> Option<Checkout> {
    let mut read = Checkout::default();
    for record in status.split('\0').filter(|record| !record.is_empty()) {
        if let Some(oid) = record.strip_prefix("# branch.oid ") {
            read.head = (oid != "(initial)").then(|| oid.to_owned());
        } else if let Some(head) = record.strip_prefix("# branch.head ") {
            read.branch = (head != "(detached)").then(|| head.to_owned());
        } else if record.starts_with("# ") {
            // Other headers (upstream, stash) say nothing the check reads.
        } else if let Some(path) = record.strip_prefix("? ") {
            read.changed += 1;
            read.paths.push(format!("untracked: {path}"));
        } else {
            let fields = match record.as_bytes().first() {
                Some(b'1') => 9,
                Some(b'u') => 11,
                _ => return None,
            };
            let path = record.splitn(fields, ' ').nth(fields - 1)?;
            read.changed += 1;
            read.paths.push(format!("modified: {path}"));
        }
    }
    Some(read)
}

/// The task clone's checkout and execs, for [`task_check::check`].
struct TaskClone<'a> {
    guest: GuestVm<'a>,
    now: &'a dyn Fn() -> Instant,
    sleep: &'a dyn Fn(Duration),
}

impl TaskClone<'_> {
    /// Just after wake, Tools can refuse an exec even after another succeeded. Only repeat
    /// read-only steps. The window bounds new attempts, each with its usual script timeout.
    fn fixed_step(
        &self,
        step: &'static str,
        exec: impl Fn() -> Result<CmdOutput, String>,
    ) -> Result<CmdOutput, ActionError> {
        const WINDOW: Duration = Duration::from_secs(30);
        const INTERVAL: Duration = Duration::from_secs(1);
        let deadline = (self.now)() + WINDOW;
        loop {
            let output = exec().map_err(|_| exec_failed())?;
            if output.code == Some(125) && (self.now)() + INTERVAL < deadline {
                (self.sleep)(INTERVAL);
                if (self.now)() < deadline {
                    continue;
                }
            }
            if let Some(error) = vmpal_failed(step, &output) {
                return Err(error);
            }
            return Ok(output);
        }
    }

    /// [`QUIET_GIT_BODY`]'s status for `args`.
    fn quiet_git(&self, args: &[&str]) -> Result<i32, ActionError> {
        let output = self.fixed_step("quiet_git", || {
            self.guest.bash(QUIET_GIT_BODY, args, SCRIPT_TIMEOUT)
        })?;
        output.code.ok_or_else(exec_failed)
    }

    fn command(
        &self,
        step: &'static str,
        folder: &str,
        command: &str,
        timeout: Duration,
    ) -> Result<(i64, Vec<u8>), ActionError> {
        let argv = ["/bin/bash", "-ec", RUN_BODY, "orbit-check", folder, command];
        let output = self
            .guest
            .exec(argv.map(str::to_owned).into(), timeout)
            .map_err(|error| {
                tracing::warn!(%step, error = %orbit_redact::redact_tail(&error, 3), "vmpal exec did not run");
                exec_failed()
            })?;
        ran(step, &output)
    }
}

impl Steps for TaskClone<'_> {
    fn resolve(&self, application: &str) -> Result<(String, String), ActionError> {
        let argv = [
            "/bin/bash",
            "-c",
            task_check::RESOLVE,
            "orbit-resolve",
            GUEST_WORKSPACE,
            application,
        ];
        let output = self.fixed_step("resolve", || {
            self.guest
                .exec(argv.map(str::to_owned).into(), SCRIPT_TIMEOUT)
        })?;
        if !output.success {
            return Err(task_check::unavailable());
        }
        task_check::resolved(output.stdout.as_bytes()).ok_or_else(task_check::unavailable)
    }

    fn read(&self) -> Result<Checkout, ActionError> {
        let output =
            self.fixed_step("read", || self.guest.bash(STATUS_BODY, &[], SCRIPT_TIMEOUT))?;
        if !output.success {
            return Err(read_failed());
        }
        checkout(&output.stdout).ok_or_else(read_failed)
    }

    fn merged(&self, round: &MergeRound, candidate: &Commit) -> Result<bool, ActionError> {
        for parent in [round.head.as_str(), round.base.as_str()] {
            let ancestry = [
                "merge-base",
                "--is-ancestor",
                "--end-of-options",
                parent,
                candidate.as_str(),
            ];
            match self.quiet_git(&ancestry)? {
                0 => {}
                1 => return Ok(false),
                // Git refused: a parent the checkout does not hold is not merged; anything else is Git failing.
                _ => {
                    return match self.quiet_git(&["cat-file", "-e", "--end-of-options", parent])? {
                        1 => Ok(false),
                        _ => Err(ActionError::coded(
                            "git.read_failed",
                            "Could not read the merge round's commits in the task checkout.",
                        )),
                    };
                }
            }
        }
        Ok(true)
    }

    fn run(
        &self,
        folder: &str,
        command: &str,
        timeout: Duration,
    ) -> Result<(i64, Vec<u8>), ActionError> {
        self.command("run", folder, command, timeout)
    }

    fn run_limited(
        &self,
        folder: &str,
        command: &str,
        limit: Duration,
    ) -> Result<task_check::TimedRun, ActionError> {
        let argv = ["/bin/bash", "-ec", RUN_BODY, "orbit-check", folder, command];
        let output = self
            .guest
            .exec(argv.map(str::to_owned).into(), limit)
            .map_err(|_| exec_failed())?;
        match ran("run_limited", &output) {
            Ok((status, tail)) => Ok(task_check::TimedRun::Exited(status, tail)),
            Err(_) if output.code == Some(124) => {
                Ok(task_check::TimedRun::Deadline(output.stdout.into_bytes()))
            }
            Err(error) => Err(error),
        }
    }

    fn report_file(&self) -> Result<Option<String>, ActionError> {
        let (code, raw) =
            self.command("report_file", "/", task_check::REPORT_FILE, SCRIPT_TIMEOUT)?;
        Ok(task_check::report_path(code, raw))
    }

    /// VMPal keeps only the last 16 KiB as text. Read in base64 chunks so a split UTF-8 character survives.
    fn read_report(&self, path: &str) -> Option<Vec<u8>> {
        use base64::{Engine, engine::general_purpose::STANDARD};
        const CHUNK: usize = 12 * 1024;
        let mut raw = Vec::new();
        loop {
            let count = CHUNK.min(orbit_proto::instance_check::REPORT_BYTES + 1 - raw.len());
            let command = format!(
                r#"/usr/bin/perl -MFcntl=:DEFAULT -MMIME::Base64 -e '
                sysopen(my $f, $ARGV[0], O_RDONLY | O_NOFOLLOW | O_NONBLOCK) or exit 1;
                -f $f && -o $f && (stat $f)[3] == 1 or exit 1;
                defined sysseek($f, $ARGV[1], 0) or exit 1;
                defined sysread($f, my $data, $ARGV[2]) or exit 1;
                print encode_base64($data, "");
            ' {} {} {count}"#,
                task_check::quoted(path),
                raw.len()
            );
            let (code, encoded) = self
                .command("read_report", "/", &command, SCRIPT_TIMEOUT)
                .ok()?;
            if code != 0 {
                return None;
            }
            let bytes = STANDARD.decode(encoded).ok()?;
            if bytes.len() > count {
                return None;
            }
            raw.extend_from_slice(&bytes);
            if bytes.len() < count || raw.len() > orbit_proto::instance_check::REPORT_BYTES {
                return Some(raw);
            }
        }
    }

    fn remove_report(&self, path: &str) {
        let _ = self.command(
            "remove_report",
            "/",
            &format!("/bin/rm -rf -- {}", task_check::quoted(path)),
            SCRIPT_TIMEOUT,
        );
    }
}

/// The command's status and output from its launcher's run: only a launcher that exited 0 with a status on standard
/// error answers; VMPal's own 124 and 125 never pass for the command's.
fn ran(step: &'static str, output: &CmdOutput) -> Result<(i64, Vec<u8>), ActionError> {
    if let Some(error) = vmpal_failed(step, output) {
        return Err(error);
    }
    let status = output
        .stderr
        .lines()
        .rev()
        .find(|line| !line.is_empty())
        .and_then(|line| line.parse::<u8>().ok());
    match (output.code, status) {
        (Some(0), Some(status)) => Ok((i64::from(status), output.stdout.clone().into_bytes())),
        _ => Err(exec_failed()),
    }
}

/// `instance.check`.
///
/// # Errors
/// `validation.failed`, `instance.check_input_invalid`, `instance.check_candidate_unavailable`, `git.read_failed` and
/// `instance.exec_failed`.
pub(crate) fn run(host: &dyn Host, params: &Value) -> Result<Value, ActionError> {
    let order: Check = parse("instance.check", params)?;
    if !in_workspace(&order.application) {
        return Err(ActionError::coded(
            "instance.check_input_invalid",
            "Invalid application folder.",
        ));
    }
    task_check::branch(&order)?;
    let clone = TaskClone {
        guest: GuestVm::new(host, order.instance_id),
        now: &Instant::now,
        sleep: &std::thread::sleep,
    };
    task_check::check(&clone, &order).map(|checked| json!(checked))
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use orbit_proto::instance_check::Checked;

    use super::super::cli::VmpalCommand;
    use super::super::guest::local::LocalGuest;
    use super::*;

    fn order(commit: &str, command: Option<&str>) -> Value {
        json!({
            "instance_id": 7,
            "candidate_commit": commit,
            "application": "/srv/workspace/app",
            "command": command,
        })
    }

    fn answer(host: &dyn Host, value: &Value) -> Result<Checked, ActionError> {
        Ok(serde_json::from_value(run(host, value)?).expect("checked"))
    }

    fn checked(host: &LocalGuest, commit: &str, command: &str) -> Result<Checked, ActionError> {
        answer(host, &order(commit, Some(command)))
    }

    fn on_branch(host: &LocalGuest, commit: &str, command: &str) -> Result<Checked, ActionError> {
        let mut value = order(commit, Some(command));
        value["branch"] = json!("task");
        answer(host, &value)
    }

    #[test]
    fn guest_report_survives_the_launcher_output_limit_and_is_removed() {
        let guest = LocalGuest::new();
        let head = guest.repository();
        // A single launcher read would lose the opening brace and verdict.
        let command = r#"
printf '%s' "$ORBIT_CHECK_REPORT_PATH"
printf '{"status":"passed","exit_code":0,%20000s"steps":[{"group":"rust","step":"test","result":"passed","seconds":3.4}]}' '' > "$ORBIT_CHECK_REPORT_PATH"
"#;
        let answer = checked(&guest, &head, command).expect("ran");
        assert_eq!(answer.exit_code, 0);
        assert_eq!(answer.report.unwrap().steps[0].seconds, Some(3.4));
        assert!(answer.output.starts_with("/tmp/orbit-check-report."));
        assert_eq!(
            std::fs::symlink_metadata(answer.output).unwrap_err().kind(),
            std::io::ErrorKind::NotFound
        );
    }

    #[test]
    fn runs_the_command_in_the_application_folder_of_the_exact_clean_head() {
        let guest = LocalGuest::new();
        let first = guest.repository();
        let passed = on_branch(&guest, &first, "cat version").expect("ran");
        assert_eq!((passed.exit_code, passed.output.as_str()), (0, "first"));
        let failed = checked(&guest, &first, "echo failure >&2; exit 7").expect("ran");
        assert_eq!((failed.exit_code, failed.output.as_str()), (7, "failure\n"));
        // A command's own 124 and 125 stay its status.
        for status in [124, 125] {
            let own = checked(&guest, &first, &format!("exit {status}")).expect("ran");
            assert_eq!(own.exit_code, status);
        }
        let noisy = checked(
            &guest,
            &first,
            "head -c 100000 /dev/zero | tr '\\0' a; echo END; exit 3",
        )
        .expect("ran");
        assert_eq!(
            (noisy.exit_code, noisy.output.len()),
            (3, task_check::OUTPUT_BYTES)
        );
        assert!(noisy.output.ends_with("aEND\n"));
        let none = answer(&guest, &order(&first, None)).expect("ran");
        assert_eq!((none.exit_code, none.output.as_str()), (0, ""));
    }

    #[test]
    fn a_differing_checkout_is_a_failed_check_that_runs_nothing() {
        let guest = LocalGuest::new();
        let first = guest.repository();
        std::fs::write(guest.workspace.join("app/version"), "second").expect("write");
        std::fs::write(guest.workspace.join("app/new file"), "x").expect("write");
        let dirty = checked(&guest, &first, "echo ran").expect("refused");
        assert_eq!(dirty.exit_code, 1);
        assert!(dirty.output.starts_with(task_check::BEFORE_HEADING));
        assert!(
            dirty.output.contains("modified: app/version\n"),
            "{}",
            dirty.output
        );
        assert!(
            dirty.output.contains("untracked: app/new file\n"),
            "{}",
            dirty.output
        );
        assert!(!dirty.output.contains("ran\n"), "{}", dirty.output);
        std::fs::remove_file(guest.workspace.join("app/new file")).expect("remove");
        let second = guest.commit_file("app/version", "second");
        let stale = checked(&guest, &first, "echo ran").expect("refused");
        assert!(
            stale
                .output
                .contains(&format!("expected HEAD {first}, got {second}\n"))
        );
        guest.git(&["checkout", "-q", "-b", "other"]);
        let wrong = on_branch(&guest, &second, "echo ran").expect("refused");
        assert!(
            wrong
                .output
                .contains("expected branch 'task', got 'other'\n")
        );
        guest.git(&["checkout", "-q", "--detach"]);
        let detached = on_branch(&guest, &second, "echo ran").expect("refused");
        assert!(
            detached
                .output
                .contains("expected branch 'task', but HEAD is detached\n")
        );
        assert_eq!(checked(&guest, &second, "true").expect("ran").exit_code, 0);
        let mut bad = order(&second, Some("true"));
        bad["branch"] = json!("../foo");
        assert_eq!(
            answer(&guest, &bad).unwrap_err().code(),
            "instance.check_input_invalid"
        );
    }

    #[test]
    fn a_passing_command_that_changes_the_checkout_fails_the_check() {
        let guest = LocalGuest::new();
        let first = guest.repository();
        let untracked = on_branch(&guest, &first, "echo built; touch artifact").expect("ran");
        assert_eq!(untracked.exit_code, 1);
        assert!(untracked.output.starts_with("built\n"));
        assert!(untracked.output.contains(task_check::AFTER_PASS_HEADING));
        assert!(
            untracked.output.contains("untracked: app/artifact\n"),
            "{}",
            untracked.output
        );
        std::fs::remove_file(guest.workspace.join("app/artifact")).expect("remove");
        let switched = on_branch(&guest, &first, "git switch -q -c elsewhere").expect("ran");
        assert!(
            switched
                .output
                .contains("expected branch 'task', got 'elsewhere'\n")
        );
        guest.git(&["checkout", "-q", "task"]);
        let failed = checked(&guest, &first, "touch artifact; exit 7").expect("ran");
        assert_eq!(failed.exit_code, 7);
        assert!(failed.output.contains(task_check::AFTER_FAIL_HEADING));
        // Git that cannot read the checkout after the command is an error, whatever the command's status.
        for status in ["0", "7"] {
            let guest = LocalGuest::new();
            let first = guest.repository();
            let error = checked(&guest, &first, &format!("rm -rf ../.git; exit {status}"))
                .expect_err(status);
            assert_eq!(error.code(), "git.read_failed", "{status}");
        }
    }

    #[test]
    fn the_command_path_adds_the_guest_tool_folders_and_homebrew() {
        let guest = LocalGuest::new();
        let first = guest.repository();
        let path = checked(&guest, &first, "printf '%s' \"$PATH\"").expect("ran");
        let home = guest.home.display().to_string();
        assert!(
            path.output.starts_with(&format!(
                "{home}/.vite-plus/bin:{home}/.local/bin:{home}/.cargo/bin:{home}/.bun/bin:/opt/homebrew/bin:/opt/homebrew/sbin:"
            )),
            "{}",
            path.output
        );
    }

    #[test]
    fn the_workspace_configuration_cannot_run_a_program_or_hide_a_change() {
        let guest = LocalGuest::new();
        let first = guest.repository();
        let marker = guest.home.join("ran");
        let program = guest.home.join("monitor");
        std::fs::write(
            &program,
            format!("#!/bin/sh\ntouch '{}'\nexit 1\n", marker.display()),
        )
        .expect("write");
        std::fs::set_permissions(
            &program,
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .expect("chmod");
        guest.git(&["config", "core.fsmonitor", program.to_str().expect("utf8")]);
        guest.git(&[
            "config",
            "core.hooksPath",
            guest.home.to_str().expect("utf8"),
        ]);
        assert_eq!(
            checked(&guest, &first, "cat version")
                .expect("ran")
                .exit_code,
            0
        );
        assert!(!marker.exists(), "the workspace's monitor ran");
        let excludes = guest.home.join("excludes");
        std::fs::write(&excludes, "*\n").expect("write");
        guest.git(&[
            "config",
            "core.excludesFile",
            excludes.to_str().expect("utf8"),
        ]);
        std::fs::write(guest.workspace.join("app/planted"), "x").expect("write");
        let hidden = checked(&guest, &first, "echo ran").expect("planted file");
        assert!(
            hidden.output.contains("untracked: app/planted\n"),
            "{}",
            hidden.output
        );
    }

    #[test]
    fn the_application_folder_must_exist_and_resolve_inside_the_workspace() {
        let guest = LocalGuest::new();
        guest.repository();
        let root = guest.workspace.parent().expect("parent").to_path_buf();
        std::fs::create_dir_all(root.join("workspace2/app")).expect("sibling");
        std::fs::create_dir_all(root.join("outside")).expect("outside");
        for (name, target) in [
            ("escape", root.join("outside")),
            ("sibling", root.join("workspace2")),
        ] {
            std::os::unix::fs::symlink(&target, guest.workspace.join(name)).expect("link");
            guest.git(&["add", name]);
            let commit = guest.commit_file(&format!("{name}.note"), "x");
            let mut value = order(&commit, Some("echo ran"));
            value["application"] = json!(format!("/srv/workspace/{name}"));
            let error = answer(&guest, &value).expect_err(name);
            assert_eq!(
                error.code(),
                "instance.check_candidate_unavailable",
                "{name}"
            );
        }
        // A missing folder is an error, even when the checkout is also stale.
        let mut missing = order(&"f".repeat(40), Some("true"));
        missing["application"] = json!("/srv/workspace/missing");
        assert_eq!(
            answer(&guest, &missing).unwrap_err().code(),
            "instance.check_candidate_unavailable"
        );
        for application in ["/etc", "/srv/workspace/../etc", "app", "/srv/workspacex"] {
            let mut bad = order(&"f".repeat(40), Some("true"));
            bad["application"] = json!(application);
            assert_eq!(
                answer(&guest, &bad).unwrap_err().code(),
                "instance.check_input_invalid",
                "{application}"
            );
        }
    }

    #[test]
    fn a_merge_round_answers_unmerged_for_the_agent_and_errors_for_git() {
        let guest = LocalGuest::new();
        let head = guest.repository();
        guest.git(&["checkout", "-q", "-b", "main"]);
        let base = guest.commit_file("base", "pin");
        guest.git(&["checkout", "-q", "-b", "side", "task"]);
        let without_base = guest.commit_file("side", "no pin");
        guest.git(&["checkout", "-q", "task"]);
        guest.git(&["merge", "-q", "--no-ff", "-m", "merge", "main"]);
        let merged = guest.git(&["rev-parse", "HEAD"]);
        let round = |candidate: &str, parent: &str| {
            let mut value = order(candidate, Some("true"));
            value["merge_round"] = json!({"head": parent, "base": base, "base_branch": "main"});
            answer(&guest, &value)
        };
        assert_eq!(round(&merged, &head).expect("answer").exit_code, 0);
        // The prior head itself, or a parent the checkout lacks: not merged.
        guest.git(&["checkout", "-q", &head]);
        assert_eq!(round(&head, &head).expect("answer").exit_code, 1);
        guest.git(&["checkout", "-q", &without_base]);
        assert_eq!(round(&without_base, &head).expect("answer").exit_code, 1);
        guest.git(&["checkout", "-q", "task"]);
        assert_eq!(
            round(&merged, &"1".repeat(40)).expect("answer").exit_code,
            1
        );
        // Git writing to standard error (an unreachable alternate store, a deprecation warning) is an error.
        let alternates = guest.workspace.join(".git/objects/info/alternates");
        std::fs::write(&alternates, "/nonexistent/objects\n").expect("alternates");
        assert_eq!(
            round(&merged, &"1".repeat(40)).unwrap_err().code(),
            "git.read_failed"
        );
        std::fs::remove_file(&alternates).expect("remove");
        guest.git(&["config", "core.fsyncObjectFiles", "true"]);
        assert_eq!(round(&merged, &head).unwrap_err().code(), "git.read_failed");
    }

    /// Script only the named body or command. After the last answer the local guest runs it.
    struct Stopped<'a> {
        guest: &'a LocalGuest,
        target: &'a str,
        codes: &'a [Option<i32>],
        stderr: &'a str,
        skip: usize,
        attempts: Cell<usize>,
        elapsed: Cell<Duration>,
    }

    impl<'a> Stopped<'a> {
        fn new(
            guest: &'a LocalGuest,
            target: &'a str,
            codes: &'a [Option<i32>],
            stderr: &'a str,
        ) -> Self {
            Self {
                guest,
                target,
                codes,
                stderr,
                skip: 0,
                attempts: Cell::new(0),
                elapsed: Cell::default(),
            }
        }

        fn check(&self, value: &Value) -> Result<Checked, ActionError> {
            let order: Check = parse("instance.check", value)?;
            let start = Instant::now();
            let clone = TaskClone {
                guest: GuestVm::new(self, order.instance_id),
                now: &|| start + self.elapsed.get(),
                sleep: &|delay| self.elapsed.set(self.elapsed.get() + delay),
            };
            task_check::check(&clone, &order)
        }
    }

    impl Host for Stopped<'_> {
        fn run(&self, command: &VmpalCommand) -> Result<CmdOutput, String> {
            if let VmpalCommand::Exec { command: argv, .. } = command {
                // The Project command may be prefixed with the report path export.
                let script = if argv[2] == RUN_BODY {
                    &argv[5]
                } else {
                    &argv[2]
                };
                if script.ends_with(self.target) {
                    let attempt = self.attempts.get();
                    self.attempts.set(attempt + 1);
                    if attempt >= self.skip
                        && let Some(&code) = self.codes.get(attempt - self.skip)
                    {
                        return Ok(CmdOutput {
                            success: code == Some(0),
                            code,
                            signal: None,
                            stdout: "partial".into(),
                            stderr: self.stderr.into(),
                        });
                    }
                }
            }
            self.guest.run(command)
        }

        fn copy_in(&self, name: &str, path: &str, contents: &[u8]) -> Result<CmdOutput, String> {
            self.guest.copy_in(name, path, contents)
        }
    }

    #[test]
    fn retries_only_the_fixed_step_that_could_not_run() {
        let guest = LocalGuest::new();
        let parent = guest.repository();
        let head = guest.commit_file("other", "second");
        let mut value = order(&head, Some(r#"printf x >> "$HOME/runs"; cat version"#));
        value["merge_round"] = json!({"head": parent, "base": parent, "base_branch": "main"});

        for (body, skip, attempts) in [
            (task_check::RESOLVE, 0, 3),
            (QUIET_GIT_BODY, 0, 4), // Two parents.
            (STATUS_BODY, 1, 4),    // Fail only after the command.
        ] {
            let mut host = Stopped::new(&guest, body, &[Some(125); 2], "");
            host.skip = skip;
            let checked = host.check(&value).expect("recovered");
            assert_eq!((checked.exit_code, checked.output.as_str()), (0, "first"));
            assert_eq!(host.attempts.get(), attempts);
            assert_eq!(host.elapsed.get(), Duration::from_secs(2));
        }
        assert_eq!(
            std::fs::read(guest.home.join("runs")).expect("one run per check"),
            b"xxx"
        );
    }

    #[test]
    fn persistent_125_warns_once_with_the_step_and_redacted_stderr_tail() {
        let guest = LocalGuest::new();
        let value = order(&guest.repository(), None);
        let stderr = "discarded\nTools connected\nghp_ABCDEFGHIJKLMNOPQRSTUVWXYZ012345\nrefused\n";
        let host = Stopped::new(&guest, STATUS_BODY, &[Some(125); 60], stderr);
        let log = guest.home.join("events");
        // With a single subscriber, tracing can cache a parallel test's lack of interest
        // in this warning. Keep both dispatches registered so it checks each thread.
        let _silent = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::new());
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .with_writer(std::fs::File::create(&log).expect("log"))
            .finish();
        let error = tracing::subscriber::with_default(subscriber, || host.check(&value))
            .expect_err("retry window elapsed");
        assert_eq!(error.code(), "instance.exec_failed");
        assert!(!error.message().contains("ghp_"));
        assert_eq!(host.attempts.get(), 30);
        assert_eq!(host.elapsed.get(), Duration::from_secs(29));
        let events = std::fs::read_to_string(log).expect("events");
        assert_eq!(events.matches("WARN").count(), 1);
        assert!(events.contains("step=read"));
        assert!(events.contains("code=125"));
        assert!(events.contains("stderr=Tools connected | [REDACTED] | refused"));
        assert!(!events.contains("ghp_"));
    }

    #[test]
    fn a_fixed_step_stops_on_a_timeout_or_missing_status() {
        let guest = LocalGuest::new();
        let value = order(&guest.repository(), None);
        for code in [Some(124), None] {
            let codes = [code];
            let host = Stopped::new(&guest, task_check::RESOLVE, &codes, "");
            assert_eq!(
                host.check(&value).unwrap_err().code(),
                "instance.exec_failed"
            );
            assert_eq!(host.attempts.get(), 1);
            assert!(host.elapsed.get().is_zero());
        }
    }

    #[test]
    fn a_125_never_repeats_a_project_command_objective_or_deliverable() {
        let guest = LocalGuest::new();
        let head = guest.repository();
        let mut value = order(&head, Some("cat version"));
        value["objectives"] = json!([{"id": "verify", "command": "echo objective"}]);
        value["deliverables"] = json!([{
            "id": "test", "directory": "app", "command": "echo delivered", "covered": false
        }]);
        for command in ["cat version", "echo objective", "echo delivered"] {
            let host = Stopped::new(&guest, command, &[Some(125)], "");
            assert_eq!(
                host.check(&value).unwrap_err().code(),
                "instance.exec_failed"
            );
            assert_eq!(host.attempts.get(), 1, "{command}");
            assert!(host.elapsed.get().is_zero());
        }
    }

    #[test]
    fn only_a_vmpal_deadline_times_out_a_deliverable() {
        let guest = LocalGuest::new();
        let head = guest.repository();
        let mut value = order(&head, None);
        value["deliverables"] = json!([{
            "id": "test", "directory": "app", "command": "cat version; exit 124", "covered": false
        }]);
        let own = answer(&guest, &value).expect("command ran");
        assert_eq!(own.failed_command().unwrap().exit_code, Some(124));
        assert_eq!(own.deliverables[0].output, "first");
        let stopped = answer(
            &Stopped::new(&guest, "cat version; exit 124", &[Some(124)], ""),
            &value,
        )
        .expect("deadline verdict");
        assert_eq!(stopped.failed_command().unwrap().exit_code, None);
        assert!(
            stopped.deliverables[0]
                .output
                .contains("15-minute per-command")
        );
    }

    #[test]
    fn vmpal_timeouts_and_failures_are_errors_not_the_commands_status() {
        let guest = LocalGuest::new();
        let first = guest.repository();
        let stopped = |code, stderr| {
            answer(
                &Stopped::new(&guest, "true", &[code], stderr),
                &order(&first, Some("true")),
            )
        };
        for (code, stderr) in [
            (Some(124), ""),
            (Some(125), ""),
            (None, ""),
            (Some(124), "0\n"),
        ] {
            let error = stopped(code, stderr).expect_err("stopped");
            assert_eq!(error.code(), "instance.exec_failed");
            assert!(error.message().contains("VMPal"), "{}", error.message());
        }
        // A launcher that stopped before reporting a status is no verdict either.
        for (code, stderr) in [(Some(1), ""), (Some(0), ""), (Some(0), "256\n")] {
            let error = stopped(code, stderr).expect_err("no status");
            assert_eq!(error.code(), "instance.exec_failed");
        }
        let reported = stopped(Some(0), "124\n").expect("ran");
        assert_eq!(
            (reported.exit_code, reported.output.as_str()),
            (124, "partial")
        );
    }

    #[test]
    fn porcelain_v2_records_read_as_a_checkout() {
        let status = "# branch.oid abc\0# branch.head task\0# branch.upstream x\0\
                      1 .M N... 100644 100644 100644 aaa bbb dir/a file\0\
                      u UU N... 100644 100644 100644 100644 aaa bbb ccc conflict\0? new one\0";
        let read = checkout(status).expect("read");
        assert_eq!(
            (read.head.as_deref(), read.branch.as_deref(), read.changed),
            (Some("abc"), Some("task"), 3)
        );
        assert_eq!(
            read.paths,
            [
                "modified: dir/a file",
                "modified: conflict",
                "untracked: new one"
            ]
        );
        let fresh = checkout("# branch.oid (initial)\0# branch.head (detached)\0").expect("read");
        assert_eq!((fresh.head, fresh.branch), (None, None));
        assert_eq!(
            checkout("2 R. N... 100644 100644 100644 aaa bbb R100 to\0from\0"),
            None
        );
    }
}
