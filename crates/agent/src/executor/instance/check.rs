//! Runs the Project check in the task instance, using the existing checkout and dependencies.

use std::{
    io::{self, BufRead},
    time::Instant,
};

use orbit_agent::task_check;
use orbit_git::HardenedGit;
use orbit_incus::{Local, LocalCommand};
use orbit_proto::{
    ActionError,
    instance_check::{Check, Checked, TIMEOUT},
};
use serde_json::{Value, json};

use super::{Context, WORKSPACE, conn, container_name, git_at, in_workspace, parse, project_of};
use crate::executor::cancellation;

const OUTPUT_BYTES: usize = 16 * 1024;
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
// The first byte comes from this launcher, before the Project command runs: [`task_check::VERIFIED`] once the checkout
// matches the delivery, or [`task_check::REFUSED`] with what differs. The command runs in a child, never `exec`, so the
// launcher always compares the checkout again after it. The launcher keeps stdout open until the command exits, even if
// the command closes its output. Keep the checked-out branch and refuse any mismatch so the check can reuse the
// Instance's prepared dependencies.
//
// Git runs through `orbit_git` ([`HardenedGit::SHELL_PREAMBLE`]): the workspace's own configuration cannot start a
// program (`core.fsmonitor`, hooks) before the prefix byte, nor hide changes behind `core.worktree` or
// `core.excludesFile`.
const LAUNCH_HEAD: &str = r#"
branch=$3
"#;
const LAUNCH_RUN: &str = r#"
cd -- "$2"
IFS= read -r -d '' script || :
printf '\001'
code=0
(
  if [[ -r "$4" ]]; then . "$4"; fi
  exec /bin/bash -e /dev/fd/3
) 3< <(printf '%s' "$script") 2>&1 || code=$?
"#;

/// The launcher script: [`HardenedGit::SHELL_PREAMBLE`], [`task_check::CHECKOUT_DRIFT`], the comparison before the
/// command, the command, and the comparison after it.
fn launch_script() -> String {
    HardenedGit::script(&format!(
        "{}{LAUNCH_HEAD}{}{LAUNCH_RUN}{}exit \"$code\"\n",
        task_check::CHECKOUT_DRIFT,
        task_check::before_command(),
        task_check::after_command(),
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
    argv.extend(
        [
            "/bin/bash",
            "-ec",
            launch,
            "orbit-check",
            commit,
            application,
            branch,
            &runtime_profile(prefix),
        ]
        .map(str::to_owned),
    );
    argv
}

fn merge_round_refused() -> Value {
    json!(Checked {
        exit_code: 1,
        output: "The merge round must deliver a new commit containing the prior PR head and the pinned default-branch commit.".into(),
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
        use orbit_git::{Answer, HistoryInput, HistoryQuery, NodeSystem, history_read};

        let candidate = order.candidate_commit.as_str();
        let queries = [&round.head, &round.base].map(|parent| {
            HistoryQuery::IsAncestor([parent.as_str().to_owned(), candidate.to_owned()])
        });
        let at = git_at(&project, &name)?;
        let merged = HistoryInput::new(WORKSPACE, Vec::from(queries))
            .and_then(|input| history_read(&NodeSystem::new(), &input.at(Some(at))))
            .is_ok_and(|history| history.answers == [Answer::Bool(true), Answer::Bool(true)]);
        if order.candidate_commit == round.head || !merged {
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
        max_output: OUTPUT_BYTES + 1,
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
    interpret(result.code, &result.stdout).map(|checked| json!(checked))
}

/// The answer for the launcher's exit status and output: the command's status and output once it ran, a failed check
/// with what differs when the checkout did not match, or an error when the launcher gave no verdict.
fn interpret(code: i64, stdout: &[u8]) -> Result<Checked, ActionError> {
    match task_check::verdict(stdout) {
        task_check::Verdict::Ran(output) => Ok(Checked {
            exit_code: code,
            output: String::from_utf8_lossy(output).into_owned(),
        }),
        task_check::Verdict::Refused(output) => Ok(Checked {
            exit_code: 1,
            output: String::from_utf8_lossy(output).into_owned(),
        }),
        task_check::Verdict::Unverified => Err(ActionError::coded(
            "instance.check_candidate_unavailable",
            "Could not read the task checkout or reach the application folder in the Instance.",
        )),
    }
}

fn output_tail(reader: &mut dyn BufRead) -> io::Result<Vec<u8>> {
    let mut prefix = [0];
    if reader.read(&mut prefix)? == 0 {
        return Ok(Vec::new());
    }
    let mut output = Vec::with_capacity(OUTPUT_BYTES + 1);
    output.push(prefix[0]);
    let mut chunk = [0; 8192];
    loop {
        let count = reader.read(&mut chunk)?;
        if count == 0 {
            return Ok(output);
        }
        let excess = (output.len() + count).saturating_sub(OUTPUT_BYTES + 1);
        output.drain(1..1 + excess);
        output.extend_from_slice(&chunk[..count]);
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::Write,
        path::Path,
        process::{Command, Stdio},
    };

    use orbit_agent::task_check::VERIFIED;
    use orbit_proto::{ActionError, instance_check::Checked};

    use super::{argv, interpret, launch_script, runtime_profile};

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

    /// Runs the launcher as the container would after `runuser`, with `profile` as the runtime file.
    fn launch_with(
        folder: &Path,
        commit: &str,
        branch: &str,
        profile: &str,
        script: &[u8],
    ) -> (i64, Vec<u8>) {
        let mut child = Command::new("/bin/bash")
            .args(["-ec", &launch_script(), "orbit-check", commit])
            .arg(folder.join("app"))
            .args([branch, profile])
            .current_dir(folder)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(script).unwrap();
        let done = child.wait_with_output().unwrap();
        (i64::from(done.status.code().unwrap()), done.stdout)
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
        let (code, stdout) = launch_with(
            folder,
            commit,
            branch,
            "/nonexistent/runtime.sh",
            script.as_bytes(),
        );
        interpret(code, &stdout)
    }

    #[test]
    fn verifies_the_exact_clean_head_before_running_the_check_in_the_app_folder() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path();
        let first = repository(folder);
        let (code, stdout) = launch_with(folder, &first, "", "/nonexistent", b"cat version");
        assert_eq!(code, 0);
        assert_eq!(stdout, [vec![VERIFIED], b"first".to_vec()].concat());

        let failed = check(folder, &first, "", "echo failure >&2; exit 7");
        assert_eq!((failed.exit_code, failed.output.as_str()), (7, "failure\n"));
        // Standard input reaches the command whole.
        let piped = check(folder, &first, "", "printf '%s' \"$(pwd)\"");
        assert_eq!(piped.output, folder.join("app").display().to_string());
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
    fn a_command_cannot_forge_the_verdict_byte() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path();
        let first = repository(folder);
        let forged = check(folder, &first, "", "printf '\\002refused'; exit 0");
        assert_eq!(
            (forged.exit_code, forged.output.as_str()),
            (0, "\u{2}refused")
        );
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
        // A launcher that wrote nothing (Incus or `runuser` failed) is no verdict either.
        assert!(interpret(126, b"").is_err());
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
        let (code, stdout) = launch_with(
            &folder,
            &first,
            "task",
            profile.to_str().unwrap(),
            b"printf '%s %s' \"$PATH\" \"$VP_HOME\"",
        );
        let checked = interpret(code, &stdout).unwrap();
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
