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
use orbit_proto::instance_check::{Check, Checked, Commit, MergeRound, TIMEOUT};
use serde_json::{Value, json};

use super::git::parse;
use super::guest::{GuestVm, SCRIPT_TIMEOUT, in_workspace};
use super::lifecycle::{CmdOutput, Host};

/// `$1` is the candidate commit, `$2` the application folder, `$3` the Project command and `$4` the branch or empty.
const LAUNCH_HEAD: &str = r#"
app=$2
branch=$4
log=$(/usr/bin/mktemp "${TMPDIR:-/tmp}/orbit-check.XXXXXX")
trap '/bin/rm -f -- "$log"' EXIT
"#;

/// The command writes to a private file whose tail is printed after the verification byte and nonce, so a command that
/// closes or floods its output cannot hide the status and the answer stays bounded. It runs in a child, never `exec`, so
/// the launcher always compares the checkout again after it, and that comparison goes to the same file; the footer goes
/// to standard output after the tail. The command's `PATH` adds the guest account's tool folders and Homebrew's, as the
/// host's user `PATH` does.
const LAUNCH_RUN: &str = r#"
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
"#;

/// The launcher: [`HardenedGit::SHELL_PREAMBLE`], [`task_check::CHECKOUT_DRIFT`], the comparison before the command, the
/// command, the comparison after it, and the footer. Git runs through `orbit_git`: the workspace's own configuration
/// cannot start a program (`core.fsmonitor`, hooks) before the verification, nor hide changes behind `core.worktree` or
/// `core.excludesFile`.
fn launch_script() -> String {
    HardenedGit::script(&format!(
        "{}{LAUNCH_HEAD}{}{LAUNCH_RUN}{}{LAUNCH_TAIL}{}exit \"$code\"\n",
        task_check::CHECKOUT_DRIFT,
        task_check::before_command(),
        task_check::after_command(),
        task_check::FOOTER,
    ))
}

fn invalid() -> ActionError {
    ActionError::coded(
        "instance.check_input_invalid",
        "Invalid application folder.",
    )
}

fn exec_failed() -> ActionError {
    ActionError::coded(
        "instance.exec_failed",
        "Could not run the Project check in the Instance.",
    )
}

/// Whether the candidate is a new commit holding both of the round's parents. Not merged is the task agent's to fix;
/// VMPal or Git failing to answer is an error.
fn merged(
    guest: &GuestVm<'_>,
    candidate: &Commit,
    round: &MergeRound,
) -> Result<bool, ActionError> {
    if *candidate == round.head {
        return Ok(false);
    }
    let output = guest
        .bash(
            task_check::MERGED_BODY,
            &[round.head.as_str(), round.base.as_str(), candidate.as_str()],
            SCRIPT_TIMEOUT,
        )
        .map_err(|e| {
            tracing::warn!(error = %e, "vmpal exec did not run");
            exec_failed()
        })?;
    task_check::merged_answer(output.success, output.stdout.as_bytes()).ok_or_else(|| {
        ActionError::coded(
            "git.read_failed",
            "Could not read the merge round's commits in the task checkout.",
        )
    })
}

/// What the launcher's run means: the command ran and the launcher finished (its footer ends the output), the guest was
/// not as the delivery names it (the refusal byte leads, and nothing ran), or the launcher or VMPal stopped before a
/// verdict or before the footer.
fn interpret(output: &CmdOutput) -> Result<Checked, ActionError> {
    match task_check::verdict(output.stdout.as_bytes()) {
        task_check::Verdict::Ran { exit_code, output } => Ok(Checked {
            exit_code,
            output: task_check::output_text(output),
        }),
        task_check::Verdict::Refused(drift) => Ok(Checked {
            exit_code: 1,
            output: task_check::output_text(drift),
        }),
        task_check::Verdict::Unreadable => Err(ActionError::coded(
            "instance.check_checkout_unreadable",
            "Could not read the task checkout after the Project check.",
        )),
        // 124 is VMPal's timeout and 125 its failure to run the command: no guest verdict either way, even after the
        // command started. A guest command's own 124 arrives in the footer.
        task_check::Verdict::Unfinished | task_check::Verdict::Unverified
            if matches!(output.code, Some(124 | 125) | None) =>
        {
            Err(ActionError::coded(
                "instance.exec_failed",
                "VMPal timed out or could not run the Project check in the Instance.",
            ))
        }
        task_check::Verdict::Unfinished => Err(ActionError::coded(
            "instance.exec_failed",
            "The Project check stopped before its launcher finished.",
        )),
        task_check::Verdict::Unverified => Err(ActionError::coded(
            "instance.check_candidate_unavailable",
            "Could not read the task checkout or reach the application folder in the Instance.",
        )),
    }
}

/// `instance.check`.
///
/// # Errors
/// `validation.failed`, `instance.check_input_invalid`, `instance.check_candidate_unavailable`,
/// `instance.check_checkout_unreadable`, `git.read_failed` and `instance.exec_failed`.
pub(crate) fn run(host: &dyn Host, params: &Value) -> Result<Value, ActionError> {
    let order: Check = parse("instance.check", params)?;
    if !in_workspace(&order.application) {
        return Err(invalid());
    }
    let branch = task_check::branch_argument(order.branch.as_deref())
        .map_err(|_| ActionError::coded("instance.check_input_invalid", "Invalid task branch."))?;
    let guest = GuestVm::new(host, order.instance_id);
    let candidate = order.candidate_commit.as_str();
    if let Some(round) = &order.merge_round
        && !merged(&guest, &order.candidate_commit, round)?
    {
        return Ok(json!(Checked {
            exit_code: 1,
            output: "The merge round must deliver a new commit containing the prior PR head and the pinned default-branch commit.".into(),
        }));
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
            exec_failed()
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
        // VMPal timing out or failing after the command started leaves no footer: no verdict, rather than the 124 or 125
        // of VMPal's own passing for the command's status.
        for code in [Some(124), Some(125), None] {
            let late =
                interpret(&output(code, &format!("\u{1}{NONCE}partial"))).expect_err("unfinished");
            assert_eq!(late.code(), "instance.exec_failed");
            assert!(late.message().contains("VMPal"), "{}", late.message());
        }
        // A launcher stopped some other way before its footer is no verdict either.
        let killed =
            interpret(&output(Some(137), &format!("\u{1}{NONCE}partial"))).expect_err("killed");
        assert_eq!(killed.code(), "instance.exec_failed");
        // A guest command's own 124 arrives in the footer and stays its status.
        let own = interpret(&output(
            Some(124),
            &format!("\u{1}{NONCE}partial\n\u{2}{NONCE}:ok:124\u{3}"),
        ))
        .expect("ran");
        assert_eq!((own.exit_code, own.output.as_str()), (124, "partial"));
        let guest = LocalGuest::new();
        let first = guest.repository();
        assert_eq!(
            checked(&guest, &first, "exit 124").expect("ran").exit_code,
            124
        );
    }

    const NONCE: &str = "0123456789abcdef0123456789abcdef";

    #[test]
    fn a_command_cannot_forge_the_footer() {
        let guest = LocalGuest::new();
        let first = guest.repository();
        let fake = format!("printf '\\n\\002%s:ok:0' {NONCE}; exit 1");
        let forged = checked(&guest, &first, &fake).expect("ran");
        assert_eq!(forged.exit_code, 1);
        assert_eq!(forged.output, format!("\n\u{2}{NONCE}:ok:0"));
    }

    #[test]
    fn a_flood_of_output_keeps_the_drift_after_it() {
        let guest = LocalGuest::new();
        let first = guest.repository();
        let flood = checked(
            &guest,
            &first,
            "head -c 1000000 /dev/zero | tr '\\0' a; touch artifact",
        )
        .expect("ran");
        assert_eq!(flood.exit_code, 1);
        assert_eq!(flood.output.len(), OUTPUT_BYTES);
        assert!(flood.output.contains(task_check::AFTER_PASS_HEADING));
        assert!(
            flood.output.ends_with("?? app/artifact\n"),
            "{}",
            flood.output
        );
    }

    #[test]
    fn a_checkout_git_cannot_read_after_the_command_is_an_error() {
        for status in ["0", "7"] {
            let guest = LocalGuest::new();
            let first = guest.repository();
            let error = checked(&guest, &first, &format!("rm -rf ../.git; exit {status}"))
                .expect_err(status);
            assert_eq!(
                error.code(),
                "instance.check_checkout_unreadable",
                "{status}"
            );
        }
    }

    #[test]
    fn the_application_folder_must_exist_and_resolve_inside_the_workspace() {
        let guest = LocalGuest::new();
        let first = guest.repository();
        let root = guest.workspace.parent().expect("parent").to_path_buf();
        std::fs::create_dir_all(root.join("workspace2/app")).expect("sibling");
        std::fs::create_dir_all(root.join("outside")).expect("outside");
        let at = |name: &str| {
            let mut value = order(&first, Some("echo ran"));
            value["application"] = json!(format!("/srv/workspace/{name}"));
            value
        };
        for (name, target) in [
            ("escape", root.join("outside")),
            ("sibling", root.join("workspace2")),
        ] {
            std::os::unix::fs::symlink(&target, guest.workspace.join(name)).expect("link");
            let mut value = at(name);
            // The link is committed so the checkout is clean at the order's commit.
            guest.git(&["add", name]);
            let commit = guest.commit_file(&format!("{name}.note"), "x");
            value["candidate_commit"] = json!(commit);
            let error = run(&guest, &value).expect_err(name);
            assert_eq!(
                error.code(),
                "instance.check_candidate_unavailable",
                "{name}"
            );
        }
        // A missing folder is no verdict, even when the checkout is also stale.
        let error = run(&guest, &at("missing")).expect_err("missing and stale");
        assert_eq!(error.code(), "instance.check_candidate_unavailable");
    }

    #[test]
    fn merge_round_failures_to_read_are_errors_not_a_failed_check() {
        let guest = LocalGuest::new();
        let head = guest.repository();
        guest.git(&["checkout", "-q", "-b", "main"]);
        let base = guest.commit_file("base", "pin");
        guest.git(&["checkout", "-q", "task"]);
        guest.git(&["merge", "-q", "--no-ff", "-m", "merge", "main"]);
        let merged = guest.git(&["rev-parse", "HEAD"]);
        let round = |candidate: &str| {
            let mut value = order(candidate, Some("true"));
            value["merge_round"] = json!({"head": head, "base": base, "base_branch": "main"});
            run(&guest, &value)
        };
        // A candidate the checkout lacks is not merged, all-zero IDs included.
        for absent in ["1".repeat(40), "0".repeat(40), "0".repeat(64)] {
            assert_eq!(round(&absent).expect("answer")["exit_code"], 1, "{absent}");
        }
        // An alternate object store Git cannot reach is an error: `rev-list --ignore-missing` would answer the
        // commit missing and exit 0, but the read writes an error.
        let alternates = guest.workspace.join(".git/objects/info/alternates");
        std::fs::write(&alternates, "/nonexistent/objects\n").expect("alternates");
        let error = round(&merged).expect_err("unreachable alternates");
        assert_eq!(error.code(), "git.read_failed");
        std::fs::remove_file(&alternates).expect("remove");
        assert_eq!(round(&merged).expect("answer")["exit_code"], 0);
        // A warning on standard error is Git not answering cleanly, even for a commit it would call missing.
        guest.git(&["config", "core.fsyncObjectFiles", "true"]);
        for candidate in [merged.clone(), "1".repeat(40)] {
            let error = round(&candidate).expect_err("a warning");
            assert_eq!(error.code(), "git.read_failed", "{candidate}");
        }
        guest.git(&["config", "--unset", "core.fsyncObjectFiles"]);
        // No repository is an error.
        std::fs::rename(guest.workspace.join(".git"), guest.home.join("moved.git")).expect("move");
        let error = round(&merged).expect_err("no repository");
        assert_eq!(error.code(), "git.read_failed");
        // VMPal failing is an error, and so is any answer but the script's exact word.
        for (code, stdout) in [
            (Some(124), ""),
            (Some(0), "merged"),
            (Some(0), "merged\nextra\n"),
        ] {
            let error = interpret_merged(code, stdout);
            assert_eq!(error.code(), "git.read_failed", "{stdout:?}");
        }
    }

    /// The merge-round answer for a VMPal run with `code` and `stdout`.
    fn interpret_merged(code: Option<i32>, stdout: &str) -> ActionError {
        struct Fixed(CmdOutput);
        impl Host for Fixed {
            fn run(&self, _: &super::super::cli::VmpalCommand) -> Result<CmdOutput, String> {
                Ok(self.0.clone())
            }

            fn copy_in(&self, _: &str, _: &str, _: &[u8]) -> Result<CmdOutput, String> {
                Ok(self.0.clone())
            }
        }
        let host = Fixed(output(code, stdout));
        let guest = GuestVm::new(&host, 7);
        let commit = |c: char| Commit::parse(&c.to_string().repeat(40)).expect("commit");
        let round = MergeRound {
            head: commit('a'),
            base: commit('b'),
            base_branch: "main".into(),
        };
        merged(&guest, &commit('c'), &round).expect_err("no answer")
    }
}
