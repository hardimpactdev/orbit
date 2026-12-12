//! `instance.check`: the Project's `task_check` command, run in the task clone with `vmpal exec --cwd`.
//!
//! The same contract as the Linux executor (`executor/instance/check.rs`): the command runs only when the guest's HEAD is
//! the candidate commit and its work tree is clean, and the answer is the command's exit status with the last 16 KiB of its
//! combined output. The guest's own Git configuration cannot run a program before that verification
//! ([`HardenedGit`]). VMPal's `exec` has no standard input, so the command is one more argument of the launcher.

use orbit_git::HardenedGit;
use orbit_proto::ActionError;
use orbit_proto::instance_check::{Check, Checked, TIMEOUT};
use serde_json::{Value, json};

use super::git::parse;
use super::guest::{GuestVm, SCRIPT_TIMEOUT, in_workspace};
use super::lifecycle::{CmdOutput, Host};

/// What the launcher prints once the guest is verified, before the Project command runs.
const VERIFIED: char = '\u{1}';

/// `$1` is the candidate commit, `$2` the application folder and `$3` the Project command. The command writes to a
/// private file whose tail is printed after the verification byte, so a command that closes or floods its output cannot
/// hide the status and the answer stays bounded. Git runs through `orbit_git`: the workspace's own configuration cannot
/// start a program (`core.fsmonitor`, hooks) before the verification, nor hide changes behind `core.worktree` or
/// `core.excludesFile`.
const LAUNCH_BODY: &str = r#"
candidate=$(orbit_git rev-parse --verify "$1^{commit}")
head=$(orbit_git rev-parse --verify HEAD)
status=$(orbit_git -c core.excludesFile=/dev/null status --porcelain --untracked-files=normal --ignore-submodules=none)
[[ "$candidate" == "$1" && "$head" == "$1" && -z "$status" ]] || exit 1
cd -- "$2"
log=$(/usr/bin/mktemp "${TMPDIR:-/tmp}/orbit-check.XXXXXX")
trap '/bin/rm -f -- "$log"' EXIT
printf '\001'
code=0
/bin/bash -e -c "$3" >"$log" 2>&1 || code=$?
/usr/bin/tail -c 16384 "$log"
exit "$code"
"#;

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
/// names it (nothing ran), or VMPal could not run the launcher at all.
fn interpret(output: &CmdOutput) -> Result<Checked, ActionError> {
    if let Some(tail) = output.stdout.strip_prefix(VERIFIED) {
        return Ok(Checked {
            exit_code: i64::from(output.code.unwrap_or(1)),
            output: tail.to_owned(),
        });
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
        "The delivery must name the current commit in a clean task checkout with an accessible application folder.",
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
    let launch = HardenedGit::script(LAUNCH_BODY);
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

        // Neither a dirty tree nor a stale commit runs anything.
        std::fs::write(guest.workspace.join("app/version"), "second").expect("write");
        let dirty = checked(&guest, &first, "echo ran").expect_err("dirty");
        assert_eq!(dirty.code(), "instance.check_candidate_unavailable");
        guest.git(&["commit", "-qam", "second"]);
        let stale = checked(&guest, &first, "echo ran").expect_err("stale");
        assert_eq!(stale.code(), "instance.check_candidate_unavailable");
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
        let hidden = checked(&guest, &first, "echo ran").expect_err("planted file");
        assert_eq!(hidden.code(), "instance.check_candidate_unavailable");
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
        // A timeout after the command started keeps what it printed.
        let late = interpret(&output(Some(124), "\u{1}partial")).expect("ran");
        assert_eq!((late.exit_code, late.output.as_str()), (124, "partial"));
    }
}
