//! `instance.check`: the Project's `task_check` command, run in the task clone with `vmpal exec --cwd`.
//!
//! The same contract as the Linux executor (`executor/instance/check.rs`, through [`task_check`]): the command runs only
//! when the guest's HEAD is the candidate commit, on the order's branch when it names one, and its work tree is clean;
//! the answer is the command's exit status with the last 16 KiB of its combined output. A checkout that differs, before
//! the command or after a command that exited 0, is a failed check that says what differs, for the task agent to fix.
//! The guest's own Git configuration cannot run a program before that verification ([`HardenedGit`]). VMPal's `exec`
//! has no standard input, so the command is one more argument of the launcher.

use orbit_agent::task_check;
use orbit_git::HardenedGit;
use orbit_proto::ActionError;
use orbit_proto::instance_check::{Check, Checked, TIMEOUT};
use serde_json::{Value, json};

use super::git::parse;
use super::guest::{GuestVm, SCRIPT_TIMEOUT, in_workspace};
use super::lifecycle::{CmdOutput, Host};

/// `$1` is the candidate commit, `$2` the application folder, `$3` the Project command and `$4` the branch or empty.
const LAUNCH_HEAD: &str = r#"
branch=$4
"#;

/// The command writes to a private file whose tail is printed after the verification byte, so a command that closes or
/// floods its output cannot hide the status and the answer stays bounded. It runs in a child, never `exec`, so the
/// launcher always compares the checkout again after it, and that comparison goes to the same file. The command's `PATH`
/// adds the guest account's tool folders and Homebrew's, as the host's user `PATH` does.
const LAUNCH_RUN: &str = r#"
cd -- "$2"
log=$(/usr/bin/mktemp "${TMPDIR:-/tmp}/orbit-check.XXXXXX")
trap '/bin/rm -f -- "$log"' EXIT
printf '\001'
code=0
(
  home=${HOME:-$(cd ~ && pwd)}
  PATH="$home/.vite-plus/bin:$home/.local/bin:$home/.cargo/bin:$home/.bun/bin:/opt/homebrew/bin:/opt/homebrew/sbin:${PATH:-/usr/bin:/bin:/usr/sbin:/sbin}"
  export PATH
  exec /bin/bash -e -c "$3"
) >"$log" 2>&1 || code=$?
{
"#;

const LAUNCH_TAIL: &str = r#"
} >>"$log"
/usr/bin/tail -c 16384 "$log"
exit "$code"
"#;

/// The launcher: [`HardenedGit::SHELL_PREAMBLE`], [`task_check::CHECKOUT_DRIFT`], the comparison before the command, the
/// command, and the comparison after it. Git runs through `orbit_git`: the workspace's own configuration cannot start a
/// program (`core.fsmonitor`, hooks) before the verification, nor hide changes behind `core.worktree` or
/// `core.excludesFile`.
fn launch_script() -> String {
    HardenedGit::script(&format!(
        "{}{LAUNCH_HEAD}{}{LAUNCH_RUN}{}{LAUNCH_TAIL}",
        task_check::CHECKOUT_DRIFT,
        task_check::before_command(),
        task_check::after_command(),
    ))
}

/// Whether the guest's `$3` holds both the prior PR head (`$1`) and the pinned default-branch commit (`$2`).
const MERGED_BODY: &str = r#"
orbit_git merge-base --is-ancestor "$1" "$3"
orbit_git merge-base --is-ancestor "$2" "$3"
"#;

fn invalid() -> ActionError {
    ActionError::coded(
        "instance.check_input_invalid",
        "Invalid application folder.",
    )
}

/// What the launcher's run means: the command ran (the verification byte leads), the guest was not as the delivery
/// names it (the refusal byte leads, and nothing ran), or the launcher or VMPal stopped before a verdict.
fn interpret(output: &CmdOutput) -> Result<Checked, ActionError> {
    match task_check::verdict(output.stdout.as_bytes()) {
        task_check::Verdict::Ran(tail) => {
            return Ok(Checked {
                exit_code: i64::from(output.code.unwrap_or(1)),
                output: String::from_utf8_lossy(tail).into_owned(),
            });
        }
        task_check::Verdict::Refused(drift) => {
            return Ok(Checked {
                exit_code: 1,
                output: String::from_utf8_lossy(drift).into_owned(),
            });
        }
        task_check::Verdict::Unverified => {}
    }
    // 124 is VMPal's timeout and 125 its failure to run the command: no guest verdict either way.
    if matches!(output.code, Some(124 | 125) | None) {
        return Err(ActionError::coded(
            "instance.exec_failed",
            "Could not run the Project check in the Instance.",
        ));
    }
    Err(ActionError::coded(
        "instance.check_candidate_unavailable",
        "Could not read the task checkout or reach the application folder in the Instance.",
    ))
}

/// `instance.check`.
///
/// # Errors
/// `validation.failed`, `instance.check_input_invalid`, `instance.check_candidate_unavailable` and
/// `instance.exec_failed`.
pub(crate) fn run(host: &dyn Host, params: &Value) -> Result<Value, ActionError> {
    let order: Check = parse("instance.check", params)?;
    if !in_workspace(&order.application) {
        return Err(invalid());
    }
    let branch = task_check::branch_argument(order.branch.as_deref())
        .map_err(|_| ActionError::coded("instance.check_input_invalid", "Invalid task branch."))?;
    let guest = GuestVm::new(host, order.instance_id);
    let candidate = order.candidate_commit.as_str();
    if let Some(round) = &order.merge_round {
        let merged = guest
            .bash(
                MERGED_BODY,
                &[round.head.as_str(), round.base.as_str(), candidate],
                SCRIPT_TIMEOUT,
            )
            .is_ok_and(|output| output.success);
        if order.candidate_commit == round.head || !merged {
            return Ok(json!(Checked {
                exit_code: 1,
                output: "The merge round must deliver a new commit containing the prior PR head and the pinned default-branch commit.".into(),
            }));
        }
    }
    let command = order.command.as_deref().unwrap_or(":");
    let launch = launch_script();
    let output = guest
        .exec(
            vec![
                "/bin/bash".into(),
                "-ec".into(),
                launch,
                "orbit-check".into(),
                candidate.into(),
                order.application.clone(),
                command.into(),
                branch.into(),
            ],
            TIMEOUT,
        )
        .map_err(|e| {
            tracing::warn!(error = %e, "vmpal exec did not run");
            ActionError::coded(
                "instance.exec_failed",
                "Could not run the Project check in the Instance.",
            )
        })?;
    interpret(&output).map(|checked| json!(checked))
}

#[cfg(test)]
mod tests {
    use super::super::guest::local::LocalGuest;
    use super::*;

    /// The output the answer keeps, from the end (the launcher's `tail -c 16384`).
    const OUTPUT_BYTES: usize = 16 * 1024;

    fn order(commit: &str, command: Option<&str>) -> Value {
        json!({
            "instance_id": 7,
            "candidate_commit": commit,
            "application": "/srv/workspace/app",
            "command": command,
        })
    }

    fn checked(host: &LocalGuest, commit: &str, command: &str) -> Result<Checked, ActionError> {
        let value = run(host, &order(commit, Some(command)))?;
        Ok(serde_json::from_value(value).expect("checked"))
    }

    #[test]
    fn runs_the_command_in_the_application_folder_of_the_exact_clean_head() {
        let guest = LocalGuest::new();
        let first = guest.repository();
        let passed = checked(&guest, &first, "cat version").expect("ran");
        assert_eq!((passed.exit_code, passed.output.as_str()), (0, "first"));

        let failed = checked(&guest, &first, "echo failure >&2; exit 7").expect("ran");
        assert_eq!((failed.exit_code, failed.output.as_str()), (7, "failure\n"));

        // Neither a dirty tree nor a stale commit runs anything; each is a failed check that says what differs.
        std::fs::write(guest.workspace.join("app/version"), "second").expect("write");
        let dirty = checked(&guest, &first, "echo ran").expect("refused");
        assert_eq!(dirty.exit_code, 1);
        assert!(dirty.output.starts_with(task_check::BEFORE_HEADING));
        assert!(
            dirty.output.contains(" M app/version\n"),
            "{}",
            dirty.output
        );
        assert!(!dirty.output.contains("ran"), "{}", dirty.output);
        let second = guest.commit_file("app/version", "second");
        let stale = checked(&guest, &first, "echo ran").expect("refused");
        assert_eq!(stale.exit_code, 1);
        assert!(
            stale
                .output
                .contains(&format!("expected HEAD {first}, got {second}\n")),
            "{}",
            stale.output
        );
    }

    fn checked_on(
        host: &LocalGuest,
        commit: &str,
        branch: &str,
        command: &str,
    ) -> Result<Checked, ActionError> {
        let mut value = order(commit, Some(command));
        value["branch"] = json!(branch);
        Ok(serde_json::from_value(run(host, &value)?).expect("checked"))
    }

    #[test]
    fn a_named_branch_must_be_checked_out() {
        let guest = LocalGuest::new();
        let first = guest.repository();
        assert_eq!(
            checked_on(&guest, &first, "task", "true")
                .expect("ran")
                .exit_code,
            0
        );
        guest.git(&["checkout", "-q", "-b", "other"]);
        let wrong = checked_on(&guest, &first, "task", "echo ran").expect("refused");
        assert_eq!(wrong.exit_code, 1);
        assert!(
            wrong
                .output
                .contains("expected branch 'task', got 'other'\n"),
            "{}",
            wrong.output
        );
        guest.git(&["checkout", "-q", "--detach"]);
        let detached = checked_on(&guest, &first, "task", "echo ran").expect("refused");
        assert_eq!(detached.exit_code, 1);
        assert!(
            detached
                .output
                .contains("expected branch 'task', but HEAD is detached\n"),
            "{}",
            detached.output
        );
        // Without a branch the order keeps the older contract.
        assert_eq!(checked(&guest, &first, "true").expect("ran").exit_code, 0);
        for bad in ["../foo", "-bad", "", "a\nb"] {
            let error = checked_on(&guest, &first, bad, "true").expect_err(bad);
            assert_eq!(error.code(), "instance.check_input_invalid", "{bad:?}");
        }
    }

    #[test]
    fn a_passing_command_that_changes_the_checkout_fails_the_check() {
        let guest = LocalGuest::new();
        let first = guest.repository();
        let untracked =
            checked_on(&guest, &first, "task", "echo built; touch artifact").expect("ran");
        assert_eq!(untracked.exit_code, 1);
        assert!(
            untracked.output.starts_with("built\n"),
            "{}",
            untracked.output
        );
        assert!(untracked.output.contains(task_check::AFTER_PASS_HEADING));
        assert!(
            untracked.output.contains("?? app/artifact\n"),
            "{}",
            untracked.output
        );
        std::fs::remove_file(guest.workspace.join("app/artifact")).expect("remove");

        let switched =
            checked_on(&guest, &first, "task", "git switch -q -c elsewhere").expect("ran");
        assert_eq!(switched.exit_code, 1);
        assert!(
            switched
                .output
                .contains("expected branch 'task', got 'elsewhere'\n")
        );
        guest.git(&["checkout", "-q", "task"]);

        // A failing command keeps its status, with a note.
        let failed = checked_on(&guest, &first, "task", "touch artifact; exit 7").expect("ran");
        assert_eq!(failed.exit_code, 7);
        assert!(failed.output.contains(task_check::AFTER_FAIL_HEADING));
        std::fs::remove_file(guest.workspace.join("app/artifact")).expect("remove");

        let clean = checked_on(&guest, &first, "task", "echo ok").expect("ran");
        assert_eq!((clean.exit_code, clean.output.as_str()), (0, "ok\n"));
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
    fn keeps_the_last_16_kib_and_the_status_of_a_noisy_command() {
        let guest = LocalGuest::new();
        let first = guest.repository();
        let noisy = checked(
            &guest,
            &first,
            "head -c 100000 /dev/zero | tr '\\0' a; echo END; exit 3",
        )
        .expect("ran");
        assert_eq!(noisy.exit_code, 3);
        assert_eq!(noisy.output.len(), OUTPUT_BYTES);
        assert!(noisy.output.ends_with("aEND\n"));
        // The log file is gone.
        let none = checked(&guest, &first, "true").expect("ran");
        assert_eq!((none.exit_code, none.output.as_str()), (0, ""));
    }

    #[test]
    fn a_missing_command_is_a_passing_empty_check() {
        let guest = LocalGuest::new();
        let first = guest.repository();
        let value = run(&guest, &order(&first, None)).expect("ran");
        assert_eq!(value["exit_code"], 0);
    }

    #[test]
    fn the_workspace_configuration_cannot_run_a_program_before_verification() {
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
        let clean = checked(&guest, &first, "cat version").expect("ran");
        assert_eq!(clean.exit_code, 0);
        assert!(!marker.exists(), "the workspace's monitor ran");

        // An excludes file outside the repository would hide an untracked file.
        let excludes = guest.home.join("excludes");
        std::fs::write(&excludes, "*\n").expect("write");
        guest.git(&[
            "config",
            "core.excludesFile",
            excludes.to_str().expect("utf8"),
        ]);
        std::fs::write(guest.workspace.join("app/planted"), "x").expect("write");
        let hidden = checked(&guest, &first, "echo ran").expect("planted file");
        assert_eq!(hidden.exit_code, 1);
        assert!(
            hidden.output.contains("?? app/planted\n"),
            "{}",
            hidden.output
        );
    }

    #[test]
    fn refuses_an_application_outside_the_workspace_and_a_malformed_order() {
        let guest = LocalGuest::new();
        let first = guest.repository();
        for application in ["/etc", "/srv/workspace/../etc", "app", "/srv/workspacex"] {
            let mut bad = order(&first, Some("true"));
            bad["application"] = json!(application);
            let error = run(&guest, &bad).expect_err(application);
            assert_eq!(
                error.code(),
                "instance.check_input_invalid",
                "{application}"
            );
        }
        let error = run(&guest, &json!({"instance_id": 7})).expect_err("params");
        assert_eq!(error.code(), "validation.failed");
        assert!(guest.runs.borrow().is_empty(), "nothing reached the guest");
    }

    #[test]
    fn a_merge_round_needs_a_new_commit_holding_both_parents() {
        let guest = LocalGuest::new();
        let head = guest.repository();
        guest.git(&["checkout", "-q", "-b", "main"]);
        let base = guest.commit_file("base", "pin");
        guest.git(&["checkout", "-q", "-b", "side", "task"]);
        let without_base = guest.commit_file("side", "no pin");
        guest.git(&["checkout", "-q", "task"]);
        guest.git(&["merge", "-q", "--no-ff", "-m", "merge", "main"]);
        let merged = guest.git(&["rev-parse", "HEAD"]);
        let round = |candidate: &str| {
            let mut value = order(candidate, Some("true"));
            value["merge_round"] = json!({"head": head, "base": base, "base_branch": "main"});
            run(&guest, &value).expect("answer")
        };
        assert_eq!(round(&merged)["exit_code"], 0);
        // The prior head itself, or a commit without the pin, is not a merge-round delivery.
        assert_eq!(round(&head)["exit_code"], 1);
        assert_eq!(round(&without_base)["exit_code"], 1);
    }

    fn output(code: Option<i32>, stdout: &str) -> CmdOutput {
        CmdOutput {
            success: code == Some(0),
            code,
            stdout: stdout.into(),
            stderr: String::new(),
        }
    }

    #[test]
    fn vmpal_timeouts_and_failures_are_exec_failures_not_a_verdict() {
        for code in [Some(124), Some(125), None] {
            let error = interpret(&output(code, "")).expect_err("no verdict");
            assert_eq!(error.code(), "instance.exec_failed");
        }
        let unverified = interpret(&output(Some(1), "")).expect_err("not verified");
        assert_eq!(unverified.code(), "instance.check_candidate_unavailable");
        // A refusal is a failed check for the task agent, whatever the exit status.
        let refused =
            interpret(&output(Some(1), "\u{2}expected HEAD a, got b\n")).expect("refused");
        assert_eq!(
            (refused.exit_code, refused.output.as_str()),
            (1, "expected HEAD a, got b\n")
        );
        // No repository or application folder is no verdict.
        let guest = LocalGuest::new();
        let error = checked(&guest, &"0".repeat(40), "true").expect_err("no repository");
        assert_eq!(error.code(), "instance.check_candidate_unavailable");
        // A timeout after the command started keeps what it printed.
        let late = interpret(&output(Some(124), "\u{1}partial")).expect("ran");
        assert_eq!((late.exit_code, late.output.as_str()), (124, "partial"));
    }
}
