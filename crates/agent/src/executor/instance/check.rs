//! Runs the candidate check in the task instance, using the existing checkout and dependencies: the stages of
//! [`task_check::check`] over `orbit_git` reads in the container and Incus execs as `agent`.
//!
//! Every exec runs as `agent` through `runuser`, which gives it `agent`'s supplementary groups (`www-data`) as systemd's
//! `User=agent` gives them to Conn Server, with a fresh environment of Conn Server's non-secret unit variables
//! ([`conn::check_environment`]). The command also reads the runtime's login-shell file, which gives it the `PATH`, proxy
//! and package cache variables the runtime's systemd `DefaultEnvironment` gives Conn Server. No model key or other
//! secret reaches the check. The checkout reads run through `orbit_git` ([`WorktreeInput::verification`]), whose fixed
//! settings and repository admission keep the workspace's own configuration from starting a program or hiding a change.

use std::{
    io::{self, BufRead},
    time::{Duration, Instant},
};

use orbit_agent::task_check::{self, Checkout, OUTPUT_BYTES, Steps};
use orbit_git::{
    Answer, At, HistoryInput, HistoryQuery, NodeSystem, Worktree, WorktreeInput, history_read,
    worktree_read,
};
use orbit_incus::{Local, LocalCommand};
use orbit_proto::{
    ActionError,
    instance_check::{Check, Commit, MergeRound, REPORT_BYTES},
};
use serde_json::{Value, json};

use super::{Context, WORKSPACE, conn, container_name, git_at, in_workspace, parse, project_of};
use crate::executor::cancellation;

/// `runuser`'s own path.
const RUNUSER: &str = "/usr/sbin/runuser";
/// The `PATH` systemd starts from before the runtime folder's part (`roles::instances`' `SYSTEM_PATH`).
const SYSTEM_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
/// How long resolving the application folder may take.
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(30);

/// The command's launcher: `$1` is the runtime's login-shell file; the command travels over stdin and runs in a child,
/// with its standard error in its standard output, and its status is the launcher's.
const LAUNCH: &str = r#"
IFS= read -r -d '' script || :
code=0
(
  tools="/opt/orbit-runtime/bin:$HOME/.cargo/bin:$HOME/.bun/bin:$HOME/.local/bin"
  PATH="$tools:$PATH"
  if [[ -r "$1" ]]; then . "$1"; fi
  # Preserve managed tool precedence, even when the profile replaces PATH.
  IFS=: read -ra dirs <<< "$PATH:$tools"
  PATH=
  for dir in "${dirs[@]}"; do
    if [[ $dir == /* && :$PATH: != *":$dir:"* ]]; then PATH=${PATH:+$PATH:}$dir; fi
  done
  export PATH
  exec /bin/bash -e /dev/fd/3
) 3< <(printf '%s' "$script") 2>&1 || code=$?
if [[ ${2:-} == timed ]]; then
  printf '%03d' "$code"
else
  exit "$code"
fi
"#;

/// Open without following links or blocking on a FIFO. Check the opened descriptor before reading.
const REPORT_READ: &str = r#"/usr/bin/python3 -IS -c '
import os, stat, sys
fd = os.open(sys.argv[1], os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
info = os.fstat(fd)
if stat.S_ISREG(info.st_mode) and info.st_nlink == 1 and info.st_uid == os.getuid():
    sys.stdout.buffer.write(os.fdopen(fd, "rb").read(int(sys.argv[2])))
' "$1" "$2""#;
/// The command may have replaced its private file with a directory or link.
const REPORT_REMOVE: &str = r#"/bin/rm -rf -- "$1""#;

#[derive(Clone, Copy)]
enum Execution {
    Cancellable,
    ReportFile,
}

/// Runs an argv in the container: in a folder, with standard input, within a time. Answers its exit status and at most
/// the last `limit` bytes of its standard output.
type Exec<'a> = dyn Fn(
        &[String],
        &str,
        Option<&[u8]>,
        Duration,
        usize,
        Execution,
    ) -> Result<(i64, Vec<u8>), ActionError>
    + 'a;

/// The task instance's checkout and execs, for [`task_check::check`].
struct Instance<'a> {
    workspace: &'a str,
    /// The container and user Git reads as; `None` reads on this machine (tests).
    at: Option<At>,
    profile: String,
    exec: &'a Exec<'a>,
}

impl Instance<'_> {
    /// What Git answers `query` about the checkout's commits, or `None` when it cannot.
    fn history(&self, query: HistoryQuery) -> Option<Answer> {
        let read = HistoryInput::new(self.workspace, vec![query])
            .and_then(|input| history_read(&NodeSystem::new(), &input.at(self.at.clone())));
        match read {
            Ok(history) => history.answers.into_iter().next(),
            Err(failure) => {
                tracing::warn!(
                    code = failure.code,
                    "Could not read the candidate's changed files"
                );
                None
            }
        }
    }
}

impl Steps for Instance<'_> {
    fn resolve(&self, application: &str) -> Result<(String, String), ActionError> {
        let argv = agent_argv(
            task_check::RESOLVE,
            &["orbit-resolve", self.workspace, application],
        );
        match (self.exec)(
            &argv,
            self.workspace,
            None,
            RESOLVE_TIMEOUT,
            OUTPUT_BYTES,
            Execution::Cancellable,
        )? {
            (0, stdout) => task_check::resolved(&stdout).ok_or_else(task_check::unavailable),
            _ => Err(task_check::unavailable()),
        }
    }

    fn read(&self) -> Result<Checkout, ActionError> {
        let unreadable = |failure: orbit_git::Failure| {
            ActionError::coded(failure.code, "Could not read the task checkout.")
        };
        let input =
            WorktreeInput::verification(self.workspace, self.at.clone()).map_err(unreadable)?;
        match worktree_read(&NodeSystem::new(), &input).map_err(unreadable)? {
            Worktree::Present {
                head,
                branch,
                modified,
                untracked,
                ..
            } => Ok(Checkout {
                head,
                branch,
                changed: (modified.count + untracked.count) as usize,
                paths: modified
                    .paths
                    .iter()
                    .map(|path| format!("modified: {path}"))
                    .chain(
                        untracked
                            .paths
                            .iter()
                            .map(|path| format!("untracked: {path}")),
                    )
                    .collect(),
            }),
            _ => Err(ActionError::coded(
                "instance.check_candidate_unavailable",
                "The task checkout is missing.",
            )),
        }
    }

    fn merged(&self, round: &MergeRound, candidate: &Commit) -> Result<bool, ActionError> {
        let queries = [&round.head, &round.base].map(|parent| {
            HistoryQuery::IsAncestor([parent.as_str().to_owned(), candidate.as_str().to_owned()])
        });
        let read = HistoryInput::new(self.workspace, Vec::from(queries))
            .and_then(|input| history_read(&NodeSystem::new(), &input.at(self.at.clone())));
        match read {
            Ok(history) => Ok(history.answers == [Answer::Bool(true), Answer::Bool(true)]),
            // A parent the checkout does not hold: the task agent did not merge it.
            Err(failure) if failure.code == "git.commit_missing" => Ok(false),
            Err(failure) => Err(ActionError::coded(
                failure.code,
                "Could not read the merge round's commits in the task checkout.",
            )),
        }
    }

    fn changed_paths(&self, base: &Commit, candidate: &Commit) -> Option<Vec<String>> {
        let range = [base, candidate].map(|commit| commit.as_str().to_owned());
        match self.history(HistoryQuery::ChangedPaths(range))? {
            Answer::Paths(paths) => Some(paths),
            _ => None,
        }
    }

    fn files(
        &self,
        base: &Commit,
        candidate: &Commit,
        paths: &[&str],
    ) -> Option<Vec<(String, String)>> {
        let query = HistoryQuery::Files {
            commits: [base, candidate].map(|commit| commit.as_str().to_owned()),
            paths: paths.iter().map(|path| (*path).to_owned()).collect(),
        };
        match self.history(query)? {
            Answer::Files(files) => Some(files),
            _ => None,
        }
    }

    fn run(
        &self,
        folder: &str,
        command: &str,
        timeout: Duration,
    ) -> Result<(i64, Vec<u8>), ActionError> {
        let argv = agent_argv(LAUNCH, &["orbit-check", &self.profile]);
        (self.exec)(
            &argv,
            folder,
            Some(command.as_bytes()),
            timeout,
            OUTPUT_BYTES,
            Execution::Cancellable,
        )
    }

    fn checkpoint(&self) -> Result<(), ActionError> {
        cancellation::checkpoint()
    }

    fn report_file(&self) -> Result<Option<String>, ActionError> {
        let argv = agent_argv(task_check::REPORT_FILE, &["orbit-report"]);
        let (code, stdout) = (self.exec)(
            &argv,
            "/",
            None,
            RESOLVE_TIMEOUT,
            OUTPUT_BYTES,
            Execution::ReportFile,
        )?;
        Ok(task_check::report_path(code, stdout))
    }

    fn read_report(&self, path: &str) -> Option<Vec<u8>> {
        let limit = REPORT_BYTES + 1;
        let argv = agent_argv(REPORT_READ, &["orbit-report", path, &limit.to_string()]);
        match (self.exec)(
            &argv,
            "/",
            None,
            RESOLVE_TIMEOUT,
            limit,
            Execution::Cancellable,
        ) {
            Ok((0, raw)) => Some(raw),
            _ => None,
        }
    }

    fn remove_report(&self, path: &str) {
        let argv = agent_argv(REPORT_REMOVE, &["orbit-report", path]);
        if !matches!(
            (self.exec)(
                &argv,
                "/",
                None,
                RESOLVE_TIMEOUT,
                OUTPUT_BYTES,
                Execution::ReportFile
            ),
            Ok((0, _))
        ) {
            tracing::warn!("Could not remove the task check report file");
        }
    }
}

/// The runtime's login-shell file in the container, which `roles::instances` writes beside its systemd
/// `DefaultEnvironment` drop-in.
fn runtime_profile(prefix: &str) -> String {
    format!("/etc/profile.d/90-{prefix}-runtime.sh")
}

/// `runuser` into `agent` with its groups and a fresh environment of Conn Server's unit variables and `agent`'s names,
/// then `/bin/bash -ec script args`.
fn agent_argv(script: &str, args: &[&str]) -> Vec<String> {
    let mut argv: Vec<String> = [RUNUSER, "-u", "agent", "--", "/usr/bin/env", "-i"]
        .map(str::to_owned)
        .into();
    argv.extend(
        conn::check_environment()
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

pub(in crate::executor) fn run(ctx: &Context, params: &Value) -> Result<Value, ActionError> {
    let order: Check = parse(params)?;
    if !in_workspace(&order.application) {
        return Err(ActionError::coded(
            "instance.check_input_invalid",
            "Invalid application folder.",
        ));
    }
    task_check::branch(&order)?;
    cancellation::checkpoint()?;
    let project = project_of(&ctx.roles, order.instance_id)?;
    let name = container_name(order.instance_id);
    let signal = cancellation::signal().unwrap_or_default();
    let exec = |argv: &[String],
                cwd: &str,
                stdin: Option<&[u8]>,
                timeout: Duration,
                limit: usize,
                execution: Execution| {
        let cmd = LocalCommand {
            argv,
            uid: 0,
            gid: 0,
            cwd,
            stdin,
            max_output: limit,
        };
        let local = Local::default();
        let deadline = Instant::now() + timeout;
        let read = move |reader: &mut dyn BufRead| output_tail(reader, limit);
        let result = match execution {
            Execution::Cancellable => {
                let result = local
                    .exec_read_stdout_cancellable(&project, &name, &cmd, deadline, &signal, read);
                cancellation::checkpoint()?;
                result
            }
            // Cancellation must not lose the allocated path or interrupt its removal.
            Execution::ReportFile => local.exec_read_stdout(&project, &name, &cmd, deadline, read),
        };
        result.map(|ran| (ran.code, ran.stdout)).map_err(|error| {
            ActionError::coded(error.code, "Could not run the task check in the Instance.")
        })
    };
    let instance = Instance {
        workspace: WORKSPACE,
        at: Some(git_at(&project, &name)?),
        profile: runtime_profile(&ctx.roles.prefix),
        exec: &exec,
    };
    task_check::check(&instance, &order).map(|checked| json!(checked))
}

/// The last `limit` bytes of the output.
fn output_tail(reader: &mut dyn BufRead, limit: usize) -> io::Result<Vec<u8>> {
    let mut output = Vec::with_capacity(limit.min(OUTPUT_BYTES));
    let mut chunk = [0; 8192];
    loop {
        let count = reader.read(&mut chunk)?;
        if count == 0 {
            return Ok(output);
        }
        output.extend_from_slice(&chunk[..count]);
        let excess = output.len().saturating_sub(limit);
        output.drain(..excess);
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::Write,
        path::Path,
        process::{Command, Stdio},
        time::Duration,
    };

    use orbit_agent::task_check::{self, AFTER_FAIL_HEADING, AFTER_PASS_HEADING, BEFORE_HEADING};
    use orbit_proto::{
        ActionError,
        instance_check::{Check, Checked, Commit},
    };
    use serde_json::json;

    use super::{Instance, LAUNCH, agent_argv, output_tail, runtime_profile};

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

    /// Runs an argv here as the container would after `runuser`: from its `/bin/bash`, in `cwd`, through the same
    /// output reader.
    fn local(
        argv: &[String],
        cwd: &str,
        stdin: Option<&[u8]>,
        _: Duration,
        limit: usize,
        _: super::Execution,
    ) -> Result<(i64, Vec<u8>), ActionError> {
        let mut child = Command::new(&argv[4])
            .args(&argv[5..])
            .env("MODEL_KEY", "synthetic")
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin.unwrap_or_default())
            .unwrap();
        let done = child.wait_with_output().unwrap();
        let kept = output_tail(&mut std::io::Cursor::new(done.stdout), limit).unwrap();
        Ok((i64::from(done.status.code().unwrap_or(-1)), kept))
    }

    fn order(workspace: &Path, commit: &str, branch: Option<&str>, command: &str) -> Check {
        serde_json::from_value(json!({
            "instance_id": 7,
            "candidate_commit": commit,
            "application": workspace.join("app"),
            "command": command,
            "branch": branch,
        }))
        .unwrap()
    }

    fn check_with(workspace: &Path, profile: &str, order: &Check) -> Result<Checked, ActionError> {
        let workspace = workspace.to_str().unwrap();
        let instance = Instance {
            workspace,
            at: None,
            profile: profile.to_owned(),
            exec: &local,
        };
        task_check::check(&instance, order)
    }

    /// The Linux check reads the whole pull request once, whatever its command answers, and says when it could not.
    #[test]
    fn the_checked_diff_classifies_the_pull_requests_ui() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path();
        let base = repository(root);
        std::fs::create_dir_all(root.join("web")).unwrap();
        std::fs::write(root.join("web/view.tsx"), "one\ntwo\nthree\nfour\n").unwrap();
        git(root, &["add", "web/view.tsx"]);
        git(root, &["commit", "-qm", "view"]);
        let view = git(root, &["rev-parse", "HEAD"]);
        std::fs::create_dir_all(root.join("tests")).unwrap();
        git(root, &["mv", "web/view.tsx", "tests/view.tsx"]);
        git(root, &["commit", "-qm", "move"]);
        let moved = git(root, &["rev-parse", "HEAD"]);
        let checked = |from: Option<&str>, command: &str| {
            let mut order = order(root, &moved, Some("task"), command);
            order.preview_base = from.map(|from| Commit::parse(from).unwrap());
            check_with(root, "/nonexistent", &order).unwrap()
        };
        // Out of the web folder is a change to the UI: the old path is gone from it.
        for command in ["true", "exit 7"] {
            let preview = checked(Some(&view), command).preview.unwrap();
            assert_eq!(
                (preview.affected, preview.paths),
                (1, vec!["web/view.tsx".to_owned()])
            );
            assert_eq!(
                (preview.base.as_str(), preview.commit.as_str()),
                (view.as_str(), moved.as_str())
            );
        }
        // Over the whole pull request the view never existed.
        assert_eq!(checked(Some(&base), "true").preview.unwrap().affected, 0);
        // An unread diff is unknown and leaves the check as it is. Nothing is read when nobody asks.
        let unread = checked(Some(&"1".repeat(40)), "true");
        assert_eq!((unread.exit_code, unread.preview), (0, None));
        assert_eq!(checked(None, "true").preview, None);
    }

    /// The name of a module in a tools folder does not say who runs it. The module does.
    #[test]
    fn command_line_modules_are_no_ui_and_browser_modules_beside_them_are() {
        let folder = tempfile::tempdir().unwrap();
        let root = folder.path();
        let base = repository(root);
        let classify = |files: &[(&str, &str)]| {
            git(root, &["checkout", "-q", "-B", "task", &base]);
            for (path, text) in files {
                std::fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
                std::fs::write(root.join(path), text).unwrap();
            }
            git(root, &["add", "-A"]);
            git(root, &["commit", "-qm", "change"]);
            let mut order = order(
                root,
                &git(root, &["rev-parse", "HEAD"]),
                Some("task"),
                "true",
            );
            order.preview_base = Commit::parse(&base);
            check_with(root, "/nonexistent", &order)
                .unwrap()
                .preview
                .unwrap()
                .paths
        };
        // As in this repository: a development server and a scaffolding command.
        let server = "import { createServer } from \"node:http\";\ncreateServer().listen(4173);\n";
        let create = "#!/usr/bin/env bun\nimport { cp } from \"node:fs/promises\";\n";
        let tools = [
            ("tools/sequence-diagram/playground/server.mjs", server),
            ("conn/tools/panel-starter/scripts/create.ts", create),
            (
                "scripts/release-notes.js",
                "const [, , tag] = process.argv;\n",
            ),
            ("helpers/pack.cjs", "const fs = require('fs');\n"),
            (
                "scripts/release.ts",
                "import { execa } from 'execa'\nawait execa('npm', ['publish'])\n",
            ),
            (
                "scripts/build-icons.mjs",
                "import { icons } from '@acme/icons';\nawait icons.write('dist');\n",
            ),
            (
                "tools/codegen.js",
                "const { generate } = require('@acme/schema');\ngenerate();\n",
            ),
        ];
        for tool in tools {
            assert_eq!(classify(&[tool]), Vec::<String>::new(), "{}", tool.0);
        }
        let menu =
            "import path from \"path\";\nif (process.env.NODE_ENV) document.title = path.sep;\n";
        let views = [
            ("scripts/menu.js", menu),
            (
                "scripts/build-status.js",
                "export const status = () => document.body;\n",
            ),
            (
                "helpers/render.ts",
                "export const render = (at: Element) => at.remove();\n",
            ),
            (
                "conn/tools/panel-starter/src/notes.ts",
                "export const notes = [];\n",
            ),
            (
                "helpers/exit-code.ts",
                "export function render(process: {exitCode: number}) { document.body.textContent = String(process.exitCode) }\n",
            ),
            (
                "helpers/file.ts",
                "import type { Stats } from 'node:fs';\nexport const size = (file: Stats) => `${file.size} B`;\n",
            ),
        ];
        for view in views {
            assert_eq!(classify(&[view]), [view.0]);
        }
        let mixed: Vec<_> = tools.into_iter().chain(views).collect();
        assert_eq!(classify(&mixed).len(), views.len());
        // A page's module that becomes a tool leaves the page, and so does one that goes.
        git(root, &["checkout", "-q", "-B", "task", &base]);
        std::fs::create_dir_all(root.join("scripts")).unwrap();
        for path in ["scripts/menu.js", "scripts/gone.js"] {
            std::fs::write(root.join(path), menu).unwrap();
        }
        git(root, &["add", "-A"]);
        git(root, &["commit", "-qm", "page"]);
        let from = git(root, &["rev-parse", "HEAD"]);
        std::fs::write(root.join("scripts/menu.js"), server).unwrap();
        std::fs::remove_file(root.join("scripts/gone.js")).unwrap();
        git(root, &["commit", "-qam", "tool"]);
        let mut order = order(
            root,
            &git(root, &["rev-parse", "HEAD"]),
            Some("task"),
            "true",
        );
        order.preview_base = Commit::parse(&from);
        let left = check_with(root, "/nonexistent", &order)
            .unwrap()
            .preview
            .unwrap();
        assert_eq!(left.paths, ["scripts/gone.js", "scripts/menu.js"]);
    }

    fn check(workspace: &Path, commit: &str, branch: Option<&str>, command: &str) -> Checked {
        try_check(workspace, commit, branch, command).expect("a verdict")
    }

    fn try_check(
        workspace: &Path,
        commit: &str,
        branch: Option<&str>,
        command: &str,
    ) -> Result<Checked, ActionError> {
        check_with(
            workspace,
            "/nonexistent/runtime.sh",
            &order(workspace, commit, branch, command),
        )
    }

    #[test]
    fn objective_check_linux_launcher_uses_the_workspace_and_merges_stderr() {
        let repo = tempfile::tempdir().unwrap();
        let ws = repo.path();
        let mut order = order(ws, &repository(ws), Some("task"), "cat version");
        order.objectives = serde_json::from_value(json!([
            {"id":"root","command":"cat app/version >&2; exit 7"},
            {"id":"nested","command":"cat version","directory":"app"}
        ]))
        .unwrap();
        let checked = check_with(ws, "/nonexistent/runtime.sh", &order).unwrap();
        assert_eq!(checked.exit_code, 7);
        assert_eq!(checked.output, "first");
        assert_eq!(checked.objective_results[0].output, "first");
        assert_eq!(checked.objective_results.len(), 1);
    }

    #[test]
    fn runs_the_command_as_given_in_the_application_folder_of_a_clean_exact_head() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        let first = repository(ws);
        let passed = check(ws, &first, Some("task"), "cat version");
        assert_eq!((passed.exit_code, passed.output.as_str()), (0, "first"));
        assert!(passed.report.is_none());
        let failed = check(ws, &first, None, "echo failure >&2; exit 7");
        assert_eq!((failed.exit_code, failed.output.as_str()), (7, "failure\n"));
        assert_eq!(check(ws, &first, None, "exit 124").exit_code, 124);
        // Standard input reaches the command whole, and its folder is the physical application folder.
        let piped = check(ws, &first, None, "printf '%s' \"$(pwd -P)\"");
        let physical = std::fs::canonicalize(ws.join("app")).unwrap();
        assert_eq!(piped.output, physical.display().to_string());
    }

    #[test]
    fn a_differing_checkout_is_a_failed_check_that_runs_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        let first = repository(ws);
        std::fs::write(ws.join("app/version"), "second").unwrap();
        std::fs::write(ws.join("app/new"), "x").unwrap();
        let dirty = check(ws, &first, Some("task"), "echo ran");
        assert_eq!(dirty.exit_code, 1);
        assert!(dirty.output.starts_with(BEFORE_HEADING), "{}", dirty.output);
        assert!(
            dirty.output.contains("modified: app/version\n"),
            "{}",
            dirty.output
        );
        assert!(
            dirty.output.contains("untracked: app/new\n"),
            "{}",
            dirty.output
        );
        assert!(!dirty.output.contains("ran"));
        git(ws, &["add", "-A"]);
        git(ws, &["commit", "-qm", "second"]);
        let second = git(ws, &["rev-parse", "HEAD"]);
        let stale = check(ws, &first, None, "echo ran");
        assert!(
            stale
                .output
                .contains(&format!("expected HEAD {first}, got {second}\n"))
        );
        git(ws, &["checkout", "-q", "-b", "other"]);
        let wrong = check(ws, &second, Some("task"), "echo ran");
        assert!(
            wrong
                .output
                .contains("expected branch 'task', got 'other'\n")
        );
        git(ws, &["checkout", "-q", "--detach"]);
        let detached = check(ws, &second, Some("task"), "echo ran");
        assert!(
            detached
                .output
                .contains("expected branch 'task', but HEAD is detached\n")
        );
        assert_eq!(check(ws, &second, None, "true").exit_code, 0);
    }

    #[test]
    fn a_passing_command_that_changes_the_checkout_fails_the_check() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        let first = repository(ws);
        let reset = || {
            git(ws, &["checkout", "-q", "-f", "task"]);
            git(ws, &["reset", "-q", "--hard", &first]);
            git(ws, &["clean", "-qfd"]);
        };
        for (script, expected) in [
            ("echo built; touch artifact", "untracked: app/artifact\n"),
            ("echo changed > version", "modified: app/version\n"),
            (
                "git switch -q -c elsewhere",
                "expected branch 'task', got 'elsewhere'\n",
            ),
            (
                "git -c user.name=x -c user.email=x@x commit -q --allow-empty -m moved",
                "expected HEAD ",
            ),
        ] {
            let checked = check(ws, &first, Some("task"), script);
            assert_eq!(checked.exit_code, 1, "{script}: {}", checked.output);
            assert!(checked.output.contains(AFTER_PASS_HEADING), "{script}");
            assert!(
                checked.output.contains(expected),
                "{script}: {}",
                checked.output
            );
            reset();
        }
        let failed = check(ws, &first, None, "echo boom; touch artifact; exit 7");
        assert_eq!(failed.exit_code, 7);
        assert!(failed.output.starts_with("boom\n") && failed.output.contains(AFTER_FAIL_HEADING));
        reset();
        // Git that cannot read the checkout after the command is an error, whatever the command's status.
        let mut commit = first.clone();
        for status in ["0", "7"] {
            let error = try_check(ws, &commit, None, &format!("rm -rf ../.git; exit {status}"))
                .expect_err(status);
            assert_eq!(error.code(), "git.read_failed", "{status}");
            commit = repository(ws);
        }
    }

    #[test]
    fn the_application_folder_must_exist_and_resolve_inside_the_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let ws = root.join("workspace");
        std::fs::create_dir(&ws).unwrap();
        let first = repository(&ws);
        std::fs::create_dir_all(root.join("workspace2/app")).unwrap();
        std::fs::create_dir_all(root.join("outside")).unwrap();
        for (name, target) in [
            ("escape", root.join("outside")),
            ("sibling", root.join("workspace2")),
        ] {
            std::os::unix::fs::symlink(&target, ws.join(name)).unwrap();
            git(&ws, &["add", name]);
            git(&ws, &["commit", "-qm", name]);
            let head = git(&ws, &["rev-parse", "HEAD"]);
            let mut at = order(&ws, &head, None, "echo ran");
            at.application = ws.join(name).display().to_string();
            let error = check_with(&ws, "/nonexistent", &at).expect_err(name);
            assert_eq!(
                error.code(),
                "instance.check_candidate_unavailable",
                "{name}"
            );
        }
        // A missing folder is an error even when the checkout is also stale.
        let mut missing = order(&ws, &first, None, "true");
        missing.application = ws.join("missing").display().to_string();
        let error = check_with(&ws, "/nonexistent", &missing).expect_err("missing");
        assert_eq!(error.code(), "instance.check_candidate_unavailable");
    }

    #[test]
    fn the_command_gets_the_runtime_login_environment() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("workspace");
        std::fs::create_dir(&ws).unwrap();
        let profile = dir.path().join("runtime.sh");
        let home = dir.path();
        for path in [".cargo/bin/cargo", "runtime/bin/tool", ".local/bin/tool"] {
            let path = home.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink("/bin/true", path).unwrap();
        }
        let script = r#"test -z "${MODEL_KEY:-}"
test "$CARGO_BUILD_JOBS" = 2
test ! -v LIBSQLITE3_FLAGS
test "$(command -v cargo)" = "$HOME/.cargo/bin/cargo"
printf '%s %s' "$PATH" "$(command -v tool)""#;
        for managed in [false, true] {
            if managed {
                std::fs::write(
                    &profile,
                    r#"export PATH="$HOME/runtime/bin:.:relative::$PATH""#,
                )
                .unwrap();
            }
            let mut argv = agent_argv(LAUNCH, &["orbit-check", profile.to_str().unwrap()]);
            argv[6] = format!("HOME={}", home.display());
            let (code, raw) = local(
                &argv,
                ws.to_str().unwrap(),
                Some(script.as_bytes()),
                Duration::from_secs(5),
                4096,
                super::Execution::Cancellable,
            )
            .unwrap();
            assert_eq!(code, 0);
            let output = String::from_utf8(raw).unwrap();
            let (path, tool) = output.rsplit_once(' ').unwrap();
            assert!(path.split(':').all(|dir| Path::new(dir).is_absolute()));
            assert!(path.contains("/opt/orbit-runtime/bin:") && path.contains("/.bun/bin:"));
            assert_eq!(
                Path::new(tool),
                home.join(if managed {
                    "runtime/bin/tool"
                } else {
                    ".local/bin/tool"
                })
            );
        }
    }

    #[test]
    fn the_workspace_configuration_cannot_run_a_program_or_hide_a_change() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().join("workspace");
        std::fs::create_dir(&ws).unwrap();
        let first = repository(&ws);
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
        git(
            &ws,
            &["config", "core.fsmonitor", program.to_str().unwrap()],
        );
        git(
            &ws,
            &["config", "core.hooksPath", dir.path().to_str().unwrap()],
        );
        assert_eq!(check(&ws, &first, None, "cat version").exit_code, 0);
        assert!(!marker.exists(), "the workspace's monitor ran");
        // An excludes file outside the repository would hide an untracked file.
        let excludes = dir.path().join("excludes");
        std::fs::write(&excludes, "*\n").unwrap();
        git(
            &ws,
            &["config", "core.excludesFile", excludes.to_str().unwrap()],
        );
        std::fs::write(ws.join("app/planted"), "x").unwrap();
        let hidden = check(&ws, &first, None, "echo ran");
        assert!(
            hidden.output.contains("untracked: app/planted\n"),
            "{}",
            hidden.output
        );
        std::fs::remove_file(ws.join("app/planted")).unwrap();
        // A work tree elsewhere, or a diff program, is a repository `orbit_git` refuses (on this machine a work tree
        // elsewhere already fails its identity check): an error, not a verdict.
        for (key, value, codes) in [
            (
                "core.worktree",
                dir.path().to_str().unwrap(),
                &["git.repository_refused", "git.read_failed"][..],
            ),
            (
                "diff.external",
                "/bin/true",
                &["git.repository_refused"][..],
            ),
        ] {
            git(&ws, &["config", key, value]);
            let error = try_check(&ws, &first, None, "true").expect_err(key);
            assert!(codes.contains(&error.code()), "{key}: {}", error.code());
            git(&ws, &["config", "--unset", key]);
        }
        assert!(!marker.exists(), "the workspace's monitor ran");
    }

    #[test]
    fn a_merge_round_answers_unmerged_for_the_agent_and_errors_for_git() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        let head = repository(ws);
        git(ws, &["checkout", "-q", "-b", "main"]);
        std::fs::write(ws.join("base"), "pin").unwrap();
        git(ws, &["add", "base"]);
        git(ws, &["commit", "-qm", "base"]);
        let base = git(ws, &["rev-parse", "HEAD"]);
        git(ws, &["checkout", "-q", "-b", "side", "task"]);
        git(ws, &["commit", "-q", "--allow-empty", "-m", "side"]);
        let without_base = git(ws, &["rev-parse", "HEAD"]);
        git(ws, &["checkout", "-q", "task"]);
        git(ws, &["merge", "-q", "--no-ff", "-m", "merge", "main"]);
        let merged = git(ws, &["rev-parse", "HEAD"]);
        let round = |candidate: &str, parents: (&str, &str)| {
            let mut value = order(ws, candidate, None, "true");
            value.merge_round = Some(
                serde_json::from_value(
                    json!({"head": parents.0, "base": parents.1, "base_branch": "main"}),
                )
                .unwrap(),
            );
            value
        };
        let answer = |order: &Check| check_with(ws, "/nonexistent", order);
        assert_eq!(
            answer(&round(&merged, (&head, &base))).unwrap().exit_code,
            0
        );
        git(ws, &["checkout", "-q", &without_base]);
        let unmerged = answer(&round(&without_base, (&head, &base))).unwrap();
        assert_eq!(unmerged.exit_code, 1);
        assert_eq!(unmerged.output, task_check::MERGE_ROUND_REFUSED);
        git(ws, &["checkout", "-q", "task"]);
        // A parent the checkout does not hold: not merged.
        for absent in ["1".repeat(40), "f".repeat(40)] {
            assert_eq!(
                answer(&round(&merged, (&absent, &base))).unwrap().exit_code,
                1,
                "{absent}"
            );
        }
        // An all-zero candidate is a stale checkout, before any ancestry read.
        let zero = answer(&round(&"0".repeat(40), (&head, &base))).unwrap();
        assert!(zero.output.starts_with(BEFORE_HEADING));
        // An alternate object store Git cannot reach is an error.
        std::fs::write(
            ws.join(".git/objects/info/alternates"),
            "/nonexistent/objects\n",
        )
        .unwrap();
        let error =
            answer(&round(&merged, (&"1".repeat(40), &base))).expect_err("unreachable alternates");
        assert_eq!(error.code(), "git.read_failed");
    }

    #[test]
    fn every_exec_runs_as_agent_with_its_groups_and_conn_servers_unit_environment_only() {
        let argv = agent_argv(LAUNCH, &["orbit-check", &runtime_profile("orbit")]);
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
        let env: Vec<&str> = argv[6..]
            .iter()
            .take_while(|arg| arg.as_str() != "/bin/bash")
            .map(String::as_str)
            .collect();
        assert_eq!(
            env,
            [
                "HOME=/home/agent",
                "XDG_RUNTIME_DIR=/run/user/2750",
                "AGY_CLI_DISABLE_AUTO_UPDATE=true",
                "CARGO_BUILD_JOBS=2",
                "USER=agent",
                "LOGNAME=agent",
                "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
            ]
        );
        assert!(
            !argv
                .iter()
                .any(|arg| arg.contains("model.env") || arg.contains("MODEL_KEY"))
        );
        assert_eq!(
            argv[argv.len() - 2..],
            ["orbit-check", "/etc/profile.d/90-orbit-runtime.sh"]
        );
    }

    #[test]
    fn wrapped_command_reports_timings_but_a_symlink_cannot_supply_a_report() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        repository(ws);
        let script = ws.join("app/monorepo/task-check.sh");
        std::fs::create_dir_all(script.parent().unwrap()).unwrap();
        std::fs::write(
            &script,
            r#"#!/bin/bash
test "$#" = 0 || exit 9
printf '%s' "$ORBIT_CHECK_REPORT_PATH"
cat report.json > "$ORBIT_CHECK_REPORT_PATH"
"#,
        )
        .unwrap();
        std::fs::set_permissions(&script, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        let target = ws.join("app/report.json");
        let raw = r#"{"status":"passed","exit_code":0,"steps":[{"group":"rust","step":"test","result":"passed","seconds":3.4}]}"#;
        std::fs::write(&target, raw).unwrap();
        git(ws, &["add", "-A"]);
        git(ws, &["commit", "-qm", "report"]);
        let head = git(ws, &["rev-parse", "HEAD"]);
        let mut order = order(
            ws,
            &head,
            None,
            r#"case "$(uname -s)" in Linux) exec monorepo/task-check.sh ;; esac"#,
        );
        order.objectives =
            serde_json::from_value(json!([{"id":"failed","command":"exit 7"}])).unwrap();
        let answer = check_with(ws, "/nonexistent/runtime.sh", &order).unwrap();
        assert_eq!((answer.exit_code, answer.project_exit_code), (7, Some(0)));
        let report = answer.report.unwrap();
        assert_eq!(report.steps[0].seconds, Some(3.4));
        assert_eq!(report.steps[0].step, "test");
        assert!(!Path::new(&answer.output).exists());

        let linked = check(
            ws,
            &head,
            None,
            r#"printf '%s' "$ORBIT_CHECK_REPORT_PATH"
ln -sf "$PWD/report.json" "$ORBIT_CHECK_REPORT_PATH""#,
        );
        assert_eq!((linked.exit_code, linked.report), (0, None));
        assert!(Path::new(&linked.output).symlink_metadata().is_err());
        assert_eq!(std::fs::read_to_string(target).unwrap(), raw);
    }

    #[test]
    fn task_check_script_report_round_trips_through_the_instance_and_its_file_goes() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path();
        repository(ws);
        let script = ws.join("app/monorepo/task-check.sh");
        std::fs::create_dir_all(script.parent().unwrap()).unwrap();
        // Records the report path it was given, writes a setup-failure report there, and exits 2.
        std::fs::write(
            &script,
            "#!/bin/bash\n[ \"$1\" = --report ] || exit 9\nprintf '%s' \"$2\" > \"$(dirname \"$0\")/../../given\"\n\
             printf '{\"status\":\"setup_failure\",\"exit_code\":2,\"failures\":{\"check\":0,\"setup\":1},\"steps\":[]}' > \"$2\"\n\
             echo no toolchain; exit 2\n",
        )
        .unwrap();
        let mut permissions = std::fs::metadata(&script).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o755);
        std::fs::set_permissions(&script, permissions).unwrap();
        std::fs::write(ws.join(".gitignore"), "given\n").unwrap();
        git(ws, &["add", "-A"]);
        git(ws, &["commit", "-qm", "script"]);
        let head = git(ws, &["rev-parse", "HEAD"]);

        let answer = check(ws, &head, Some("task"), "monorepo/task-check.sh");
        assert_eq!(answer.exit_code, 2, "{}", answer.output);
        assert!(answer.report.expect("the report").is_setup_failure(2));
        let given = std::fs::read_to_string(ws.join("given")).unwrap();
        assert!(
            given.starts_with('/') && !given.starts_with(ws.to_str().unwrap()),
            "{given}"
        );
        assert!(!Path::new(&given).exists(), "the report file is removed");

        // Any other command runs as configured, with no report.
        let other = check(ws, &head, Some("task"), "monorepo/task-check.sh --plan");
        assert_eq!((other.exit_code, other.report), (9, None));
    }
}
