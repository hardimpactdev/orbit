//! Runs the Project check in the task instance, using the existing checkout and dependencies.

use std::{
    io::{self, BufRead},
    time::{Duration, Instant},
};

use orbit_agent::task_check;
use orbit_git::HardenedGit;
use orbit_incus::{Local, LocalCommand};
use orbit_proto::{
    ActionError,
    instance_check::{Check, Checked, Commit, MergeRound, TIMEOUT},
};
use serde_json::{Value, json};

use super::{Context, WORKSPACE, conn, container_name, git_at, in_workspace, parse, project_of};
use crate::executor::cancellation;

use task_check::OUTPUT_BYTES;
/// The longest the merge round's ancestry read may take.
const MERGED_TIMEOUT: Duration = Duration::from_secs(60);
/// What the reader keeps: [`task_check::VERIFIED`] and the nonce from the start, and the last [`OUTPUT_BYTES`] of the
/// output with the footer from the end.
const HEADER_BYTES: usize = 1 + task_check::NONCE_LEN;
const TAIL_BYTES: usize = OUTPUT_BYTES + task_check::FOOTER_MAX;
/// `runuser`'s own path: it starts `agent`'s session with its supplementary groups, as systemd's `User=agent` does for
/// Conn Server.
const RUNUSER: &str = "/usr/sbin/runuser";
/// The `PATH` systemd starts from before the runtime folder's part (`roles::instances`' `SYSTEM_PATH`).
const SYSTEM_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

// The launcher runs as `agent` through `runuser`, with only the environment Conn Server's unit names: no model key or
// other secret reaches the check. `$1` is the commit, `$2` the application folder, `$3` the branch or empty, and `$4`
// the runtime's login-shell file, which gives the command the `PATH`, proxy and package cache variables the runtime's
// systemd `DefaultEnvironment` gives Conn Server. The command travels over stdin.
//
// The output's frame comes from this launcher ([`task_check`]): a refusal before anything of the Project's runs, or the
// verification byte and nonce, the command's output, and the footer as the last write. The command runs in a child,
// never `exec`, so the launcher always compares the checkout again after it. The launcher keeps stdout open until the
// command exits, even if the command closes its output. Keep the checked-out branch and refuse any mismatch so the
// check can reuse the Instance's prepared dependencies.
//
// Git runs through `orbit_git` ([`HardenedGit::SHELL_PREAMBLE`]): the workspace's own configuration cannot start a
// program (`core.fsmonitor`, hooks) before the prefix byte, nor hide changes behind `core.worktree` or
// `core.excludesFile`.
const LAUNCH_HEAD: &str = r#"
app=$2
branch=$3
"#;
const LAUNCH_RUN: &str = r#"
IFS= read -r -d '' script || :
code=0
(
  if [[ -r "$4" ]]; then . "$4"; fi
  exec /bin/bash -e /dev/fd/3
) 3< <(printf '%s' "$script") 2>&1 || code=$?
"#;

/// The launcher script: [`HardenedGit::SHELL_PREAMBLE`], [`task_check::CHECKOUT_DRIFT`], the comparison before the
/// command, the command, the comparison after it, and the footer.
fn launch_script() -> String {
    HardenedGit::script(&format!(
        "{}{LAUNCH_HEAD}{}{LAUNCH_RUN}{}{}exit \"$code\"\n",
        task_check::CHECKOUT_DRIFT,
        task_check::before_command(),
        task_check::after_command(),
        task_check::FOOTER,
    ))
}

/// The runtime's login-shell file in the container, which `roles::instances` writes beside its systemd
/// `DefaultEnvironment` drop-in.
fn runtime_profile(prefix: &str) -> String {
    format!("/etc/profile.d/90-{prefix}-runtime.sh")
}

/// The launcher's argv: `runuser` into `agent` with its groups, then a fresh environment of Conn Server's unit
/// variables ([`conn::unit_environment`]) and `agent`'s names.
fn argv(launch: &str, commit: &str, application: &str, branch: &str, prefix: &str) -> Vec<String> {
    let profile = runtime_profile(prefix);
    agent_argv(
        launch,
        &["orbit-check", commit, application, branch, &profile],
    )
}

/// `runuser` into `agent` with its groups and the fresh environment of [`argv`], then `/bin/bash -ec script args`.
fn agent_argv(script: &str, args: &[&str]) -> Vec<String> {
    let mut argv: Vec<String> = [RUNUSER, "-u", "agent", "--", "/usr/bin/env", "-i"]
        .map(str::to_owned)
        .into();
    argv.extend(
        conn::unit_environment()
            .into_iter()
            .chain([
                ("USER", "agent".to_owned()),
                ("LOGNAME", "agent".to_owned()),
                ("PATH", SYSTEM_PATH.to_owned()),
            ])
            .map(|(key, value)| format!("{key}={value}")),
    );
    argv.extend(["/bin/bash", "-ec", script].map(str::to_owned));
    argv.extend(args.iter().map(|arg| (*arg).to_owned()));
    argv
}

fn merge_round_refused() -> Value {
    json!(Checked {
        exit_code: 1,
        output: "The merge round must deliver a new commit containing the prior PR head and the pinned default-branch commit.".into(),
    })
}

/// Whether the candidate is a new commit holding both of the round's parents. `run` runs a script ([`HardenedGit`]'s
/// preamble and [`task_check::MERGED_BODY`]) in the checkout with the round's head, base and candidate, and answers
/// whether it exited 0 and its standard output. A parent or candidate the checkout does not hold, all-zero IDs
/// included, is not merged, which the task agent fixes; Git or the Instance failing to answer is an error, which it
/// cannot.
fn merged(
    run: impl FnOnce(&str, [&str; 3]) -> Result<(bool, Vec<u8>), ActionError>,
    candidate: &Commit,
    round: &MergeRound,
) -> Result<bool, ActionError> {
    if *candidate == round.head {
        return Ok(false);
    }
    let script = HardenedGit::script(task_check::MERGED_BODY);
    let (success, stdout) = run(
        &script,
        [round.head.as_str(), round.base.as_str(), candidate.as_str()],
    )?;
    task_check::merged_answer(success, &stdout).ok_or_else(|| {
        ActionError::coded(
            "git.read_failed",
            "Could not read the merge round's commits in the task checkout.",
        )
    })
}

/// `orbit_git`'s admission of the checkout as a repository, as every history read makes it: its own folder, with no
/// refused configuration (`diff.external`, `core.fsmonitor` and the rest). One empty `holds` query reads nothing more and
/// names no commit, so it validates no ID.
fn admitted(repository: &str, at: Option<orbit_git::At>) -> Result<(), ActionError> {
    orbit_git::HistoryInput::new(repository, vec![orbit_git::HistoryQuery::Holds(Vec::new())])
        .and_then(|input| orbit_git::history_read(&orbit_git::NodeSystem::new(), &input.at(at)))
        .map(drop)
        .map_err(|failure| {
            ActionError::coded(
                failure.code,
                "Could not read the merge round's commits in the task checkout.",
            )
        })
}

pub(in crate::executor) fn run(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let order: Check = parse(params)?;
    if !in_workspace(&order.application) {
        return Err(ActionError::coded(
            "instance.check_input_invalid",
            "Invalid application folder.",
        ));
    }
    let branch = task_check::branch_argument(order.branch.as_deref())
        .map_err(|_| ActionError::coded("instance.check_input_invalid", "Invalid task branch."))?;
    cancellation::checkpoint()?;
    let project = project_of(&ctx.roles, order.instance_id)?;
    let name = container_name(order.instance_id);
    if let Some(round) = &order.merge_round {
        admitted(WORKSPACE, Some(git_at(&project, &name)?))?;
        let run = |script: &str, [head, base, candidate]: [&str; 3]| {
            let argv = agent_argv(script, &["orbit-merged", head, base, candidate]);
            let cmd = LocalCommand {
                argv: &argv,
                uid: 0,
                gid: 0,
                cwd: WORKSPACE,
                stdin: None,
                max_output: 4096,
            };
            Local::default()
                .exec(&project, &name, &cmd, Instant::now() + MERGED_TIMEOUT)
                .map(|ran| (ran.code == 0, ran.stdout))
                .map_err(|error| {
                    ActionError::coded(
                        error.code,
                        "Could not read the merge round's commits in the task checkout.",
                    )
                })
        };
        if !merged(run, &order.candidate_commit, round)? {
            return Ok(merge_round_refused());
        }
    }
    let launch = launch_script();
    let argv = argv(
        &launch,
        order.candidate_commit.as_str(),
        &order.application,
        branch,
        &ctx.roles.prefix,
    );
    let cmd = LocalCommand {
        argv: &argv,
        uid: 0,
        gid: 0,
        cwd: WORKSPACE,
        stdin: order.command.as_deref().map(str::as_bytes),
        max_output: HEADER_BYTES + TAIL_BYTES,
    };
    let signal = cancellation::signal().unwrap_or_default();
    let result = Local::default().exec_read_stdout_cancellable(
        &project,
        &name,
        &cmd,
        Instant::now() + TIMEOUT,
        &signal,
        output_tail,
    );
    cancellation::checkpoint()?;
    let result = result.map_err(|error| {
        ActionError::coded(
            error.code,
            "Could not run the Project check in the Instance.",
        )
    })?;
    interpret(&result.stdout).map(|checked| json!(checked))
}

/// The answer for the launcher's output: the status the launcher reported and the command's output once it finished, a
/// failed check with what differs when the checkout did not match, or an error when the launcher gave no verdict, could
/// not read the checkout after the command, or never finished.
fn interpret(stdout: &[u8]) -> Result<Checked, ActionError> {
    match task_check::verdict(stdout) {
        task_check::Verdict::Ran { exit_code, output } => Ok(Checked {
            exit_code,
            output: task_check::output_text(output),
        }),
        task_check::Verdict::Refused(output) => Ok(Checked {
            exit_code: 1,
            output: task_check::output_text(output),
        }),
        task_check::Verdict::Unreadable => Err(ActionError::coded(
            "instance.check_checkout_unreadable",
            "Could not read the task checkout after the Project check.",
        )),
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

/// Keeps the frame's start ([`HEADER_BYTES`] after [`task_check::VERIFIED`], one byte otherwise) and the last
/// [`TAIL_BYTES`] after it, so a flood of output keeps both the nonce and the footer.
fn output_tail(reader: &mut dyn BufRead) -> io::Result<Vec<u8>> {
    let mut first = [0];
    if reader.read(&mut first)? == 0 {
        return Ok(Vec::new());
    }
    let head = if first[0] == task_check::VERIFIED {
        HEADER_BYTES
    } else {
        1
    };
    let mut output = Vec::with_capacity(head + TAIL_BYTES);
    output.push(first[0]);
    let mut chunk = [0; 8192];
    loop {
        let count = reader.read(&mut chunk)?;
        if count == 0 {
            return Ok(output);
        }
        output.extend_from_slice(&chunk[..count]);
        let excess = output.len().saturating_sub(head + TAIL_BYTES);
        if excess > 0 {
            output.drain(head..head + excess);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{self, Write},
        path::Path,
        process::{Command, Stdio},
    };

    use orbit_agent::task_check::{NONCE_LEN, VERIFIED};
    use orbit_proto::{ActionError, instance_check::Checked};

    use super::{argv, interpret, launch_script, output_tail, runtime_profile};

    fn git(folder: &Path, args: &[&str]) -> String {
        let done = Command::new("/usr/bin/git")
            .args(["-c", "user.name=Orbit", "-c", "user.email=test@orbit.test"])
            .args(args)
            .current_dir(folder)
            .output()
            .unwrap();
        assert!(
            done.status.success(),
            "{}",
            String::from_utf8_lossy(&done.stderr)
        );
        String::from_utf8(done.stdout).unwrap().trim().to_owned()
    }

    /// A repository on branch `task` with `app/version` committed; answers the commit.
    fn repository(folder: &Path) -> String {
        std::fs::create_dir_all(folder.join("app")).unwrap();
        git(folder, &["init", "-q", "-b", "task"]);
        std::fs::write(folder.join("app/version"), "first").unwrap();
        git(folder, &["add", "app/version"]);
        git(folder, &["commit", "-qm", "first"]);
        git(folder, &["rev-parse", "HEAD"])
    }

    /// Runs the launcher as the container would after `runuser`, in `cwd` (with `PWD` naming it, as a login shell's
    /// may name a symlink), for the application folder `app` and `profile` as the runtime file.
    fn launch_in(
        cwd: &Path,
        app: &Path,
        [commit, branch, profile]: [&str; 3],
        script: &[u8],
    ) -> Vec<u8> {
        let mut child = Command::new("/bin/bash")
            .args(["-ec", &launch_script(), "orbit-check", commit])
            .arg(app)
            .args([branch, profile])
            .current_dir(cwd)
            .env("PWD", cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(script).unwrap();
        child.wait_with_output().unwrap().stdout
    }

    /// The answer for the launcher's output, through the reader the Instance's exec uses.
    fn answer(stdout: Vec<u8>) -> Result<Checked, ActionError> {
        let kept = output_tail(&mut io::Cursor::new(stdout)).unwrap();
        interpret(&kept)
    }

    fn launch_with(
        folder: &Path,
        commit: &str,
        branch: &str,
        profile: &str,
        script: &[u8],
    ) -> Vec<u8> {
        launch_in(
            folder,
            &folder.join("app"),
            [commit, branch, profile],
            script,
        )
    }

    fn check(folder: &Path, commit: &str, branch: &str, script: &str) -> Checked {
        try_check(folder, commit, branch, script).expect("a verdict")
    }

    fn try_check(
        folder: &Path,
        commit: &str,
        branch: &str,
        script: &str,
    ) -> Result<Checked, ActionError> {
        answer(launch_with(
            folder,
            commit,
            branch,
            "/nonexistent/runtime.sh",
            script.as_bytes(),
        ))
    }

    #[test]
    fn verifies_the_exact_clean_head_before_running_the_check_in_the_app_folder() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path();
        let first = repository(folder);
        let stdout = launch_with(folder, &first, "", "/nonexistent", b"cat version");
        // The frame: the verification byte, a fresh nonce, the output, and the footer under the same nonce.
        assert_eq!(stdout[0], VERIFIED);
        let nonce = std::str::from_utf8(&stdout[1..1 + NONCE_LEN]).unwrap();
        assert!(nonce.bytes().all(|b| b.is_ascii_hexdigit()), "{nonce}");
        assert_eq!(
            &stdout[1 + NONCE_LEN..],
            format!("first\n\x02{nonce}:ok:0\x03").as_bytes()
        );
        let again = launch_with(folder, &first, "", "/nonexistent", b"true");
        assert_ne!(
            &again[1..1 + NONCE_LEN],
            nonce.as_bytes(),
            "a nonce per run"
        );

        let failed = check(folder, &first, "", "echo failure >&2; exit 7");
        assert_eq!((failed.exit_code, failed.output.as_str()), (7, "failure\n"));
        // Standard input reaches the command whole, and the command keeps a missing final newline.
        let piped = check(folder, &first, "", "printf '%s' \"$(pwd)\"");
        assert_eq!(piped.output, folder.join("app").display().to_string());
        // A command that exits 124 (its own `timeout`) keeps that status.
        assert_eq!(check(folder, &first, "", "exit 124").exit_code, 124);
    }

    #[test]
    fn a_dirty_or_untracked_tree_is_a_failed_check_that_lists_the_paths() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path();
        let first = repository(folder);
        std::fs::write(folder.join("app/version"), "second").unwrap();
        std::fs::write(folder.join("app/new"), "x").unwrap();
        let dirty = check(folder, &first, "task", "echo check should not run");
        assert_eq!(dirty.exit_code, 1);
        assert!(
            dirty
                .output
                .starts_with(orbit_agent::task_check::BEFORE_HEADING)
        );
        assert!(
            dirty.output.contains(" M app/version\n"),
            "{}",
            dirty.output
        );
        assert!(dirty.output.contains("?? app/new\n"), "{}", dirty.output);
        assert!(!dirty.output.contains("should not run"));
    }

    #[test]
    fn the_preview_of_changed_paths_is_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path();
        let first = repository(folder);
        for n in 0..25 {
            std::fs::write(folder.join(format!("untracked-{n:02}")), "x").unwrap();
        }
        let dirty = check(folder, &first, "", "true");
        assert_eq!(dirty.exit_code, 1);
        assert!(
            dirty
                .output
                .contains("has 25 uncommitted or untracked paths")
        );
        assert_eq!(dirty.output.matches("?? untracked-").count(), 20);
        assert!(
            dirty.output.ends_with("... and 5 more\n"),
            "{}",
            dirty.output
        );
    }

    #[test]
    fn a_stale_commit_is_a_failed_check_naming_both_commits() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path();
        let first = repository(folder);
        std::fs::write(folder.join("app/version"), "second").unwrap();
        git(folder, &["commit", "-qam", "second"]);
        let second = git(folder, &["rev-parse", "HEAD"]);
        let stale = check(folder, &first, "task", "echo check should not run");
        assert_eq!(stale.exit_code, 1);
        assert!(
            stale
                .output
                .contains(&format!("expected HEAD {first}, got {second}\n")),
            "{}",
            stale.output
        );
        // A commit the checkout does not hold at all reads the same way.
        let missing = "0".repeat(40);
        let unknown = check(folder, &missing, "", "true");
        assert_eq!(unknown.exit_code, 1);
        assert!(unknown.output.contains(&format!("expected HEAD {missing}")));
    }

    #[test]
    fn a_named_branch_must_be_checked_out_and_no_branch_keeps_the_old_contract() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path();
        let first = repository(folder);
        git(folder, &["checkout", "-q", "-b", "other"]);
        let wrong = check(folder, &first, "task", "echo check should not run");
        assert_eq!(wrong.exit_code, 1);
        assert!(
            wrong
                .output
                .contains("expected branch 'task', got 'other'\n"),
            "{}",
            wrong.output
        );
        assert!(!wrong.output.contains("expected HEAD"), "same commit");
        assert_eq!(check(folder, &first, "", "true").exit_code, 0);

        git(folder, &["checkout", "-q", "--detach"]);
        let detached = check(folder, &first, "task", "echo check should not run");
        assert_eq!(detached.exit_code, 1);
        assert!(
            detached
                .output
                .contains("expected branch 'task', but HEAD is detached\n"),
            "{}",
            detached.output
        );
        assert_eq!(check(folder, &first, "", "true").exit_code, 0);
        git(folder, &["checkout", "-q", "task"]);
        assert_eq!(check(folder, &first, "task", "true").exit_code, 0);
    }

    #[test]
    fn a_passing_command_that_changes_the_checkout_fails_the_check() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path();
        let first = repository(folder);
        let reset = || {
            git(folder, &["checkout", "-q", "-f", "task"]);
            git(folder, &["reset", "-q", "--hard", &first]);
            git(folder, &["clean", "-qfd"]);
        };
        let pass = orbit_agent::task_check::AFTER_PASS_HEADING;
        for (script, expected) in [
            ("echo built; touch artifact", "?? app/artifact\n"),
            ("echo changed > version", " M app/version\n"),
            (
                "git switch -q -c elsewhere",
                "expected branch 'task', got 'elsewhere'\n",
            ),
            (
                "git -c user.name=x -c user.email=x@x commit -q --allow-empty -m moved",
                "expected HEAD ",
            ),
            ("git checkout -q --detach", "but HEAD is detached\n"),
        ] {
            let checked = check(folder, &first, "task", script);
            assert_eq!(checked.exit_code, 1, "{script}: {}", checked.output);
            assert!(
                checked.output.contains(pass),
                "{script}: {}",
                checked.output
            );
            assert!(
                checked.output.contains(expected),
                "{script}: {}",
                checked.output
            );
            reset();
        }
        // An explicit `exit 0` cannot skip the comparison after the command.
        let early = check(folder, &first, "", "touch artifact; exit 0");
        assert_eq!(early.exit_code, 1);
        reset();
        // A clean pass stays a pass, with the command's own output only.
        let clean = check(folder, &first, "task", "echo ok");
        assert_eq!((clean.exit_code, clean.output.as_str()), (0, "ok\n"));
    }

    #[test]
    fn a_failing_command_keeps_its_status_and_notes_a_changed_checkout() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path();
        let first = repository(folder);
        let failed = check(folder, &first, "", "echo boom; touch artifact; exit 7");
        assert_eq!(failed.exit_code, 7);
        assert!(failed.output.starts_with("boom\n"), "{}", failed.output);
        assert!(
            failed
                .output
                .contains(orbit_agent::task_check::AFTER_FAIL_HEADING)
        );
        assert!(failed.output.contains("?? app/artifact\n"));
    }

    #[test]
    fn a_command_cannot_forge_the_verdict_byte_or_the_footer() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path();
        let first = repository(folder);
        let forged = check(folder, &first, "", "printf '\\002refused'; exit 0");
        assert_eq!(
            (forged.exit_code, forged.output.as_str()),
            (0, "\u{2}refused")
        );
        // A footer the command prints, under any nonce, is only output; the launcher's own footer has the status.
        let fake = "printf '\\n\\002%s:ok:0' 0123456789abcdef0123456789abcdef; exit 1";
        let footer = check(folder, &first, "", fake);
        assert_eq!(footer.exit_code, 1);
        assert_eq!(
            footer.output,
            "\n\u{2}0123456789abcdef0123456789abcdef:ok:0"
        );
        // Without the launcher's footer (it was killed after the command printed a fake one), there is no verdict.
        let stdout = launch_with(folder, &first, "", "/nonexistent", b"true");
        let cut = stdout.len() - (2 + NONCE_LEN + 6);
        let mut killed = stdout[..cut].to_vec();
        killed.extend_from_slice(b"\n\x020123456789abcdef0123456789abcdef:ok:0");
        assert_eq!(
            answer(killed).expect_err("no footer").code(),
            "instance.exec_failed"
        );
    }

    #[test]
    fn a_flood_of_output_keeps_the_frame_and_the_drift_after_it() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path();
        let first = repository(folder);
        let flood = check(
            folder,
            &first,
            "task",
            "head -c 1000000 /dev/zero | tr '\\0' a; touch artifact",
        );
        assert_eq!(flood.exit_code, 1);
        assert!(
            flood.output.len() <= super::OUTPUT_BYTES,
            "{}",
            flood.output.len()
        );
        assert!(flood.output.starts_with('a'));
        assert!(
            flood
                .output
                .contains(orbit_agent::task_check::AFTER_PASS_HEADING)
        );
        assert!(
            flood.output.ends_with("?? app/artifact\n"),
            "{}",
            &flood.output[flood.output.len() - 200..]
        );
    }

    #[test]
    fn a_checkout_git_cannot_read_after_the_command_is_an_error() {
        for status in ["0", "7"] {
            let dir = tempfile::tempdir().unwrap();
            let folder = dir.path();
            let first = repository(folder);
            let error = try_check(
                folder,
                &first,
                "task",
                &format!("rm -rf ../.git; exit {status}"),
            )
            .expect_err(status);
            assert_eq!(
                error.code(),
                "instance.check_checkout_unreadable",
                "{status}"
            );
        }
    }

    #[test]
    fn no_repository_or_no_application_folder_is_an_error_not_a_verdict() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path();
        std::fs::create_dir(folder.join("app")).unwrap();
        let error = try_check(folder, &"0".repeat(40), "task", "true").expect_err("no repo");
        assert_eq!(error.code(), "instance.check_candidate_unavailable");

        let first = repository(folder);
        std::fs::rename(folder.join("app"), folder.join("moved")).unwrap();
        git(folder, &["add", "-A"]);
        git(folder, &["commit", "-qm", "move"]);
        let moved = git(folder, &["rev-parse", "HEAD"]);
        assert_ne!(first, moved);
        let error = try_check(folder, &moved, "", "true").expect_err("no app folder");
        assert_eq!(error.code(), "instance.check_candidate_unavailable");
        // A missing folder is no verdict even when the checkout also differs.
        let error = try_check(folder, &first, "task", "true").expect_err("stale and no folder");
        assert_eq!(error.code(), "instance.check_candidate_unavailable");
        // A launcher that wrote nothing (Incus or `runuser` failed) is no verdict either.
        assert!(interpret(b"").is_err());
    }

    #[test]
    fn the_application_folder_must_resolve_inside_the_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let workspace = root.join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        let first = repository(&workspace);
        std::fs::create_dir_all(root.join("workspace2/app")).unwrap();
        std::fs::create_dir_all(root.join("outside")).unwrap();
        let link = |name: &str, target: &Path| {
            std::os::unix::fs::symlink(target, workspace.join(name)).unwrap();
            git(&workspace, &["add", name]);
            git(&workspace, &["commit", "-qm", name]);
            git(&workspace, &["rev-parse", "HEAD"])
        };
        let args = |commit: &str| [commit.to_owned(), "task".into(), "/nonexistent".into()];
        for (name, target) in [
            ("escape", root.join("outside")),
            ("sibling", root.join("workspace2")),
        ] {
            let commit = link(name, &target);
            let [c, b, p] = args(&commit);
            let stdout = launch_in(&workspace, &workspace.join(name), [&c, &b, &p], b"echo ran");
            let error = answer(stdout).expect_err(name);
            assert_eq!(
                error.code(),
                "instance.check_candidate_unavailable",
                "{name}"
            );
        }
        // A folder inside a workspace reached through a symlink, as `/srv/workspace` is on a Mac, resolves inside it.
        let head = git(&workspace, &["rev-parse", "HEAD"]);
        assert_ne!(head, first);
        let alias = root.join("alias");
        std::os::unix::fs::symlink(&workspace, &alias).unwrap();
        let [c, b, p] = args(&head);
        let stdout = launch_in(&alias, &alias.join("app"), [&c, &b, &p], b"cat version");
        let passed = answer(stdout).expect("ran");
        assert_eq!((passed.exit_code, passed.output.as_str()), (0, "first"));
    }

    #[test]
    fn a_merge_round_answers_unmerged_for_the_agent_and_errors_for_git() {
        use orbit_proto::instance_check::{Commit, MergeRound};

        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path();
        let head = repository(folder);
        git(folder, &["checkout", "-q", "-b", "main"]);
        std::fs::write(folder.join("base"), "pin").unwrap();
        git(folder, &["add", "base"]);
        git(folder, &["commit", "-qm", "base"]);
        let base = git(folder, &["rev-parse", "HEAD"]);
        git(folder, &["checkout", "-q", "-b", "side", "task"]);
        git(folder, &["commit", "-q", "--allow-empty", "-m", "side"]);
        let without_base = git(folder, &["rev-parse", "HEAD"]);
        git(folder, &["checkout", "-q", "task"]);
        git(folder, &["merge", "-q", "--no-ff", "-m", "merge", "main"]);
        let merged_commit = git(folder, &["rev-parse", "HEAD"]);
        let commit = |text: &str| Commit::parse(text).unwrap();
        let round = MergeRound {
            head: commit(&head),
            base: commit(&base),
            base_branch: "main".into(),
        };
        let merged = |folder: &Path, candidate: &str| {
            let at = folder.to_path_buf();
            super::merged(
                move |script, args| {
                    let done = Command::new("/bin/bash")
                        .args(["-ec", script, "orbit-merged"])
                        .args(args)
                        .current_dir(&at)
                        .output()
                        .unwrap();
                    Ok((done.status.success(), done.stdout))
                },
                &commit(candidate),
                &round,
            )
        };
        assert!(merged(folder, &merged_commit).unwrap());
        // `merge-base --is-ancestor` exiting 1, the prior head itself, or a commit the checkout lacks (all-zero IDs
        // included, which `orbit_git` itself refuses as input): not merged, as on a Mac.
        assert!(!merged(folder, &without_base).unwrap());
        assert!(!merged(folder, &head).unwrap());
        for absent in ["1".repeat(40), "0".repeat(40), "0".repeat(64)] {
            assert!(!merged(folder, &absent).unwrap(), "{absent}");
        }
        // No repository is an error rather than a failed check.
        let empty = tempfile::tempdir().unwrap();
        assert!(merged(empty.path(), &merged_commit).is_err());
        // So is an alternate object store Git cannot reach: `rev-list --ignore-missing` would answer the commit missing
        // and exit 0, but the read writes an error.
        std::fs::write(
            folder.join(".git/objects/info/alternates"),
            "/nonexistent/objects\n",
        )
        .unwrap();
        let error = merged(folder, &merged_commit).expect_err("unreachable alternates");
        assert_eq!(error.code(), "git.read_failed");
        // `orbit_git` refuses a checkout whose configuration could run a program, before any ID is read; a clean one is
        // admitted, and an all-zero candidate in it stays a failed check rather than `git.input_invalid`.
        std::fs::remove_file(folder.join(".git/objects/info/alternates")).unwrap();
        let repository = folder.display().to_string();
        super::admitted(&repository, None).unwrap();
        assert!(!merged(folder, &"0".repeat(40)).unwrap());
        // A warning on standard error is Git not answering cleanly, even for a commit it would call missing.
        git(folder, &["config", "core.fsyncObjectFiles", "true"]);
        for candidate in [merged_commit.clone(), "1".repeat(40)] {
            let warned = merged(folder, &candidate).expect_err("a warning");
            assert_eq!(warned.code(), "git.read_failed", "{candidate}");
        }
        git(folder, &["config", "--unset", "core.fsyncObjectFiles"]);
        git(folder, &["config", "diff.external", "/bin/true"]);
        let refused = super::admitted(&repository, None).expect_err("refused configuration");
        assert_eq!(refused.code(), "git.repository_refused");
        // The Instance failing to run the read is its own error.
        let refused = super::merged(
            |_, _| Err(ActionError::coded("incus.api_failed", "exec failed")),
            &commit(&merged_commit),
            &round,
        );
        assert_eq!(refused.expect_err("exec").code(), "incus.api_failed");
    }

    #[test]
    fn the_command_gets_the_runtime_login_environment() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("workspace");
        std::fs::create_dir(&folder).unwrap();
        let first = repository(&folder);
        let profile = dir.path().join("runtime.sh");
        std::fs::write(
            &profile,
            "# Managed by Orbit.\nexport PATH=/opt/runtime/bin:$PATH VP_HOME=/opt/vp\n",
        )
        .unwrap();
        let stdout = launch_with(
            &folder,
            &first,
            "task",
            profile.to_str().unwrap(),
            b"printf '%s %s' \"$PATH\" \"$VP_HOME\"",
        );
        let checked = answer(stdout).unwrap();
        assert_eq!(checked.exit_code, 0);
        assert!(
            checked.output.starts_with("/opt/runtime/bin:") && checked.output.ends_with(" /opt/vp"),
            "{}",
            checked.output
        );
    }

    #[test]
    fn the_launcher_runs_as_agent_with_its_groups_and_conn_servers_unit_environment_only() {
        let argv = argv("LAUNCH", "c0ffee", "/srv/workspace/app", "task/7", "orbit");
        // `runuser -u` opens agent's session with its supplementary groups; no group option narrows them.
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
        assert!(
            !argv[..4]
                .iter()
                .any(|arg| ["-g", "-G", "--group", "--supp-group"].contains(&arg.as_str()))
        );
        let unit = super::conn::unit(
            1,
            &super::conn::Conn {
                listen: std::net::Ipv4Addr::LOCALHOST,
                port: 4801,
                label: "one.shop".into(),
                title: "Shop".into(),
            },
        );
        let env: Vec<&str> = argv[6..]
            .iter()
            .take_while(|arg| arg.as_str() != "/bin/bash")
            .map(String::as_str)
            .collect();
        for line in unit.lines() {
            if let Some(entry) = line.strip_prefix("Environment=") {
                assert!(env.contains(&entry), "missing {entry}");
            }
        }
        for entry in [
            "HOME=/home/agent",
            "USER=agent",
            "LOGNAME=agent",
            "XDG_RUNTIME_DIR=/run/user/2750",
            "AGY_CLI_DISABLE_AUTO_UPDATE=true",
            "CARGO_BUILD_JOBS=2",
            "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
        ] {
            assert!(env.contains(&entry), "missing {entry} in {env:?}");
        }
        assert_eq!(env.len(), 7, "{env:?}");
        assert!(
            !argv
                .iter()
                .any(|arg| arg.contains("model.env") || arg.contains("ORBIT_MODEL_KEY")),
            "no model secret reaches the check"
        );
        let n = argv.len();
        assert_eq!(
            argv[n - 8..],
            [
                "/bin/bash",
                "-ec",
                "LAUNCH",
                "orbit-check",
                "c0ffee",
                "/srv/workspace/app",
                "task/7"
            ]
            .map(str::to_owned)
            .into_iter()
            .chain([runtime_profile("orbit")])
            .collect::<Vec<_>>()[..]
        );
        assert_eq!(
            runtime_profile("orbit"),
            "/etc/profile.d/90-orbit-runtime.sh"
        );
    }

    #[test]
    fn the_workspace_configuration_cannot_run_a_program_or_hide_changes_before_verification() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("workspace");
        std::fs::create_dir_all(&folder).unwrap();
        let first = repository(&folder);

        // A filesystem monitor and hooks the guest planted would run before the prefix byte.
        let marker = dir.path().join("ran");
        let program = dir.path().join("monitor");
        std::fs::write(
            &program,
            format!("#!/bin/sh\ntouch '{}'\nexit 1\n", marker.display()),
        )
        .unwrap();
        std::fs::set_permissions(
            &program,
            std::os::unix::fs::PermissionsExt::from_mode(0o755),
        )
        .unwrap();
        let program = program.display().to_string();
        git(&folder, &["config", "core.fsmonitor", &program]);
        git(
            &folder,
            &["config", "core.hooksPath", dir.path().to_str().unwrap()],
        );
        let clean = check(&folder, &first, "task", "cat version");
        assert_eq!(clean.exit_code, 0, "{clean:?}");
        assert!(!marker.exists(), "the workspace's monitor ran");

        // An excludes file outside the repository would hide an untracked file.
        let excludes = dir.path().join("excludes");
        std::fs::write(&excludes, "*\n").unwrap();
        git(
            &folder,
            &["config", "core.excludesFile", excludes.to_str().unwrap()],
        );
        std::fs::write(folder.join("app/planted"), "x").unwrap();
        let hidden = check(&folder, &first, "", "echo check should not run");
        assert_eq!(hidden.exit_code, 1);
        assert!(
            hidden.output.contains("?? app/planted\n"),
            "{}",
            hidden.output
        );
        std::fs::remove_file(folder.join("app/planted")).unwrap();

        // A work tree elsewhere would answer clean for a changed workspace.
        let decoy = dir.path().join("decoy");
        std::fs::create_dir_all(decoy.join("app")).unwrap();
        std::fs::write(decoy.join("app/version"), "first").unwrap();
        git(
            &folder,
            &["config", "core.worktree", decoy.to_str().unwrap()],
        );
        std::fs::write(folder.join("app/version"), "changed").unwrap();
        let moved = check(&folder, &first, "", "echo check should not run");
        assert_eq!(moved.exit_code, 1);
        assert!(
            moved.output.contains(" M app/version\n"),
            "{}",
            moved.output
        );
        assert!(!marker.exists(), "the workspace's monitor ran");
    }
}
