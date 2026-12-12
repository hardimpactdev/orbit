//! Runs the Project check in the task Instance, using the existing checkout and dependencies.

use std::{
    io::{self, BufRead},
    time::Instant,
};

use orbit_git::HardenedGit;
use orbit_incus::{Local, LocalCommand};
use orbit_proto::{
    ActionError,
    instance_check::{Check, Checked, TIMEOUT},
};
use serde_json::{Value, json};

use super::{
    AGENT_UID, Context, WORKSPACE, container_name, git_at, in_workspace, parse, project_of,
};
use crate::executor::cancellation;

const OUTPUT_BYTES: usize = 16 * 1024;
const VERIFIED: u8 = 1;

// The command travels over stdin. The prefix byte comes from this launcher, before the Project command runs.
// Keep the checked-out branch and refuse any mismatch so the check can reuse the Instance's prepared dependencies.
// The launcher keeps stdout open until the command exits, even if the command closes its output.
// Git runs through `orbit_git` ([`HardenedGit::SHELL_PREAMBLE`]): the workspace's own configuration cannot start a program
// (`core.fsmonitor`, hooks) before the prefix byte, nor hide changes behind `core.worktree` or `core.excludesFile`.
const LAUNCH_BODY: &str = r#"
candidate=$(orbit_git rev-parse --verify "$1^{commit}")
head=$(orbit_git rev-parse --verify HEAD)
status=$(orbit_git -c core.excludesFile=/dev/null status --porcelain --untracked-files=normal --ignore-submodules=none)
[[ "$candidate" == "$1" && "$head" == "$1" && -z "$status" ]]
cd -- "$2"
IFS= read -r -d '' script || :
printf '\001'
code=0
/bin/bash -e /dev/fd/3 3< <(printf '%s' "$script") 2>&1 || code=$?
exit "$code"
"#;

/// The launcher script: [`HardenedGit::SHELL_PREAMBLE`], then [`LAUNCH_BODY`].
fn launch_script() -> String {
    HardenedGit::script(LAUNCH_BODY)
}

pub(in crate::executor) fn run(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let order: Check = parse(params)?;
    if !in_workspace(&order.application) {
        return Err(ActionError::coded(
            "instance.check_input_invalid",
            "Invalid application folder.",
        ));
    }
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
            return Ok(json!(Checked {
                exit_code: 1,
                output: "The merge round must deliver a new commit containing the prior PR head and the pinned default-branch commit.".into(),
            }));
        }
    }
    let launch = launch_script();
    let argv = [
        "/usr/bin/env",
        "HOME=/home/agent",
        "USER=agent",
        "/bin/bash",
        "-ec",
        &launch,
        "orbit-check",
        order.candidate_commit.as_str(),
        &order.application,
    ]
    .map(str::to_owned);
    let cmd = LocalCommand {
        argv: &argv,
        uid: AGENT_UID,
        gid: AGENT_UID,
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
    let Some((&VERIFIED, output)) = result.stdout.split_first() else {
        return Err(ActionError::coded(
            "instance.check_candidate_unavailable",
            "The delivery must name the current commit in a clean task checkout with an accessible application folder.",
        ));
    };
    Ok(json!(Checked {
        exit_code: result.code,
        output: String::from_utf8_lossy(output).into_owned(),
    }))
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
        process::{Command, Output, Stdio},
    };

    use super::{VERIFIED, launch_script};

    fn git(folder: &Path, args: &[&str]) -> String {
        let done = Command::new("/usr/bin/git")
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

    fn launch(folder: &Path, commit: &str, script: &[u8]) -> Output {
        let mut child = Command::new("/bin/bash")
            .args(["-ec", &launch_script(), "orbit-check", commit, "app"])
            .current_dir(folder)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(script).unwrap();
        child.wait_with_output().unwrap()
    }

    #[test]
    fn verifies_the_exact_clean_head_before_running_the_check_in_the_app_folder() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path();
        git(folder, &["init", "-q"]);
        std::fs::create_dir(folder.join("app")).unwrap();
        let file = folder.join("app/version");
        std::fs::write(&file, "first").unwrap();
        git(folder, &["add", "app/version"]);
        git(
            folder,
            &[
                "-c",
                "user.name=Orbit",
                "-c",
                "user.email=test@orbit.test",
                "commit",
                "-qm",
                "first",
            ],
        );
        let first = git(folder, &["rev-parse", "HEAD"]);
        let passed = launch(folder, &first, b"cat version");
        assert!(passed.status.success());
        assert_eq!(
            passed.stdout.as_slice(),
            [vec![VERIFIED], b"first".to_vec()].concat()
        );
        let failed = launch(folder, &first, b"echo failure >&2; exit 7");
        assert_eq!(failed.status.code(), Some(7));
        assert_eq!(&failed.stdout[1..], b"failure\n");
        std::fs::write(&file, "second").unwrap();
        let dirty = launch(folder, &first, b"echo check should not run");
        assert!(!dirty.status.success() && dirty.stdout.is_empty());
        git(
            folder,
            &[
                "-c",
                "user.name=Orbit",
                "-c",
                "user.email=test@orbit.test",
                "commit",
                "-qam",
                "second",
            ],
        );
        let stale = launch(folder, &first, b"echo check should not run");
        assert!(!stale.status.success() && stale.stdout.is_empty());
    }

    #[test]
    fn the_workspace_configuration_cannot_run_a_program_or_hide_changes_before_verification() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("workspace");
        std::fs::create_dir_all(folder.join("app")).unwrap();
        git(&folder, &["init", "-q"]);
        std::fs::write(folder.join("app/version"), "first").unwrap();
        git(&folder, &["add", "app/version"]);
        git(
            &folder,
            &[
                "-c",
                "user.name=Orbit",
                "-c",
                "user.email=test@orbit.test",
                "commit",
                "-qm",
                "first",
            ],
        );
        let first = git(&folder, &["rev-parse", "HEAD"]);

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
        let clean = launch(&folder, &first, b"cat version");
        assert!(clean.status.success(), "{clean:?}");
        assert!(!marker.exists(), "the workspace's monitor ran");

        // An excludes file outside the repository would hide an untracked file.
        let excludes = dir.path().join("excludes");
        std::fs::write(&excludes, "*\n").unwrap();
        git(
            &folder,
            &["config", "core.excludesFile", excludes.to_str().unwrap()],
        );
        std::fs::write(folder.join("app/planted"), "x").unwrap();
        let hidden = launch(&folder, &first, b"echo check should not run");
        assert!(!hidden.status.success() && hidden.stdout.is_empty());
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
        let moved = launch(&folder, &first, b"echo check should not run");
        assert!(!moved.status.success() && moved.stdout.is_empty());
        assert!(!marker.exists(), "the workspace's monitor ran");
    }
}
