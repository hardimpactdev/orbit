//! `instance.check` as plain stages, shared by the Linux executor (`executor/instance/check.rs`) and the macOS one
//! (`macos/vmpal/check.rs`), which each provide the [`Steps`]:
//!
//! 1. Resolve the workspace and the application folder physically; the folder must be inside the workspace.
//! 2. Read the checkout: the delivery's commit at HEAD, on its branch when the order names one, with a clean work tree.
//! 3. On a merge round, the candidate must be a new commit holding both the prior PR head and the pinned base.
//! 4. Run the Project command, if any, as the task agent's account. Offer it a private report file, then read and remove it.
//! 5. Run objective commands in order, even after ordinary failures. Verify the checkout after each command.
//! 6. Run command deliverables until the first failure, repeating the checkout guard after each.
//!
//! A checkout that differs is the task agent's to fix: a failed check (`exit_code: 1`) that says what differs. A step that
//! cannot run or read (no repository, Git or the host failing, a missing application folder) is an error, so the Gateway
//! does not ask the task agent to repair the host.

use std::time::{Duration, Instant};

use orbit_proto::ActionError;
use orbit_proto::instance_check::{
    Check, CheckReport, Checked, Commit, MergeRound, OBJECTIVE_OUTPUT_BYTES, ObjectiveResult,
    ObjectiveStatus, TIMEOUT,
};

use orbit_proto::instance_check::{
    COMMAND_LIMIT, CommandRecord, CommandResult, CommandStatus, DELIVERABLE_LIMIT,
    REPORTING_COMMANDS,
};

/// The most output an answer carries, from the end.
pub const OUTPUT_BYTES: usize = 16 * 1024;
/// How many changed paths a diagnostic lists.
pub const PREVIEW_PATHS: usize = 20;

/// The heading of a refusal before the command ran.
pub const BEFORE_HEADING: &str =
    "The task checkout does not match the delivery, so the check command did not run:";
/// The heading when a passing command left the checkout changed, which fails the check.
pub const AFTER_PASS_HEADING: &str =
    "The check command exited 0 but left the task checkout changed, so the check fails:";
/// The heading when a failing command also left the checkout changed.
pub const AFTER_FAIL_HEADING: &str = "The check command also left the task checkout changed:";
/// The answer when a merge round's candidate does not hold both parents.
pub const MERGE_ROUND_REFUSED: &str = "The merge round must deliver a new commit containing the prior PR head and the pinned default-branch commit.";

/// A shell body for `bash -c BODY name WORKSPACE FOLDER`: the two folders' physical paths, one per line, or a failure
/// when either cannot be entered.
pub const RESOLVE: &str = r#"cd -- "$1" && pwd -P && cd -- "$2" && pwd -P"#;

/// What a read of the checkout found.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Checkout {
    /// The commit HEAD names, `None` before the first commit.
    pub head: Option<String>,
    /// The branch HEAD names, `None` when detached.
    pub branch: Option<String>,
    /// How many paths differ from HEAD or are untracked.
    pub changed: usize,
    /// Some of them, each as `modified: <path>` or `untracked: <path>`.
    pub paths: Vec<String>,
}

impl Checkout {
    /// One line for each way the checkout differs from `commit` and, when named, `branch`, then a bounded preview of the
    /// changed paths. Empty when it matches.
    pub fn drift(&self, commit: &str, branch: Option<&str>) -> Vec<String> {
        let mut lines = Vec::new();
        if let Some(expected) = branch {
            match self.branch.as_deref() {
                Some(actual) if actual == expected => {}
                Some(actual) => lines.push(format!("expected branch '{expected}', got '{actual}'")),
                None => lines.push(format!(
                    "expected branch '{expected}', but HEAD is detached"
                )),
            }
        }
        if self.head.as_deref() != Some(commit) {
            let head = self.head.as_deref().unwrap_or("no commit");
            lines.push(format!("expected HEAD {commit}, got {head}"));
        }
        if self.changed > 0 {
            lines.push(format!(
                "the work tree has {} uncommitted or untracked paths:",
                self.changed
            ));
            lines.extend(self.paths.iter().take(PREVIEW_PATHS).cloned());
            let shown = self.paths.len().min(PREVIEW_PATHS);
            if self.changed > shown {
                lines.push(format!("... and {} more", self.changed - shown));
            }
        }
        lines
    }
}

/// A guest exit status is distinct from the runner stopping the command.
pub enum TimedRun {
    Exited(i64, Vec<u8>),
    Deadline(Vec<u8>),
}

/// What each platform provides for the stages.
pub trait Steps {
    /// The physical paths of the workspace and of `application`. An error when either cannot be entered.
    fn resolve(&self, application: &str) -> Result<(String, String), ActionError>;
    /// The checkout as it is now. An error when Git or the host cannot read it.
    fn read(&self) -> Result<Checkout, ActionError>;
    /// Whether `candidate` holds both of `round`'s parents. A parent the checkout does not hold is `false`; Git or the
    /// host failing to answer is an error.
    fn merged(&self, round: &MergeRound, candidate: &Commit) -> Result<bool, ActionError>;
    /// Runs `command` in `folder` as the task agent's account: its exit status and the end of its combined output. An
    /// error when it could not be run to an exit status (the host, a timeout).
    fn run(
        &self,
        folder: &str,
        command: &str,
        timeout: Duration,
    ) -> Result<(i64, Vec<u8>), ActionError>;
    /// Run with a guest deadline, preserving the command's own exit code even for 124.
    fn run_limited(
        &self,
        folder: &str,
        command: &str,
        limit: Duration,
    ) -> Result<TimedRun, ActionError>;
    /// Stops when the order was cancelled.
    fn checkpoint(&self) -> Result<(), ActionError> {
        Ok(())
    }
    /// Only platforms with a private report path opt in to report collection.
    fn report_file(&self) -> Result<Option<String>, ActionError> {
        Ok(None)
    }
    fn read_report(&self, _path: &str) -> Option<Vec<u8>> {
        None
    }
    fn remove_report(&self, _path: &str) {}
}

/// A mode-0600 file directly under the guest's sticky temporary directory.
pub const REPORT_FILE: &str = "umask 077 && /usr/bin/mktemp /tmp/orbit-check-report.XXXXXXXXXXXX";

/// Only accept a single mktemp basename, including for cleanup after a failed command.
pub fn report_path(code: i64, raw: Vec<u8>) -> Option<String> {
    let text = String::from_utf8(raw).ok()?;
    let path = text.strip_suffix('\n')?;
    let suffix = path.strip_prefix("/tmp/orbit-check-report.")?;
    (code == 0 && suffix.len() == 12 && suffix.bytes().all(|b| b.is_ascii_alphanumeric()))
        .then(|| path.to_owned())
}

/// Whether `command` is the task check script alone, with no argument of its own, so a report flag may be added.
pub fn reports(command: &str) -> bool {
    REPORTING_COMMANDS.contains(&command.trim())
}

/// Offer every command the report path. Keep the explicit flag for older scripts.
fn run_command(
    steps: &dyn Steps,
    folder: &str,
    command: &str,
    deadline: Instant,
) -> Result<(i64, Vec<u8>, Option<CheckReport>), ActionError> {
    let Some(path) = steps.report_file()? else {
        let (code, output) = steps.run(folder, command, remaining(deadline)?)?;
        return Ok((code, output, None));
    };
    let mut script = format!("export ORBIT_CHECK_REPORT_PATH={}\n", quoted(&path));
    if reports(command) {
        script.push_str(&format!("{} --report {}", command.trim(), quoted(&path)));
    } else {
        script.push_str(command);
    }
    let ran = remaining(deadline).and_then(|timeout| steps.run(folder, &script, timeout));
    let raw = ran.as_ref().ok().and_then(|_| steps.read_report(&path));
    steps.remove_report(&path);
    let (code, output) = ran?;
    let report = raw.and_then(|raw| CheckReport::parse(&raw, code));
    Ok((code, output, report))
}

/// `text` as one single-quoted shell word.
pub fn quoted(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// The order's branch, validated.
///
/// # Errors
/// `instance.check_input_invalid` when the order names a branch that is not a valid Git branch name
/// ([`orbit_proto::is_valid_branch`]).
pub fn branch(order: &Check) -> Result<Option<&str>, ActionError> {
    match order.branch.as_deref() {
        Some(b) if !orbit_proto::is_valid_branch(b) => Err(ActionError::coded(
            "instance.check_input_invalid",
            "Invalid task branch.",
        )),
        branch => Ok(branch),
    }
}

fn remaining(deadline: Instant) -> Result<Duration, ActionError> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
        .ok_or_else(|| ActionError::coded("instance.exec_failed", "The task check timed out."))
}

/// Runs the stages for `order`.
///
/// # Errors
/// What a step answers, and `instance.check_candidate_unavailable` for an application folder outside the workspace.
pub fn check(steps: &dyn Steps, order: &Check) -> Result<Checked, ActionError> {
    check_with_limits(steps, order, COMMAND_LIMIT, DELIVERABLE_LIMIT)
}

fn check_with_limits(
    steps: &dyn Steps,
    order: &Check,
    per_command: Duration,
    total: Duration,
) -> Result<Checked, ActionError> {
    let mut answer = check_candidate(steps, order)?;
    let deadline = Instant::now() + total;
    for item in &order.deliverables {
        let mut result = CommandResult {
            record: CommandRecord {
                id: item.id.clone(),
                command: item.command.clone(),
                status: CommandStatus::NotRun,
                exit_code: None,
                seconds: 0.0,
            },
            output: String::new(),
        };
        if answer.exit_code == 0 {
            if item.covered && order.command.is_some() {
                result.record.status = CommandStatus::Covered;
            } else {
                let code = run_deliverable(
                    steps,
                    order,
                    &item.directory,
                    &mut result,
                    per_command,
                    deadline,
                )?;
                if code != 0 {
                    answer.project_exit_code = Some(answer.exit_code);
                    answer.exit_code = code;
                }
            }
        }
        answer.deliverables.push(result);
    }
    Ok(answer)
}

/// Keep the process exit code in the record even when checkout drift changes the verdict.
fn run_deliverable(
    steps: &dyn Steps,
    order: &Check,
    directory: &str,
    result: &mut CommandResult,
    per_command: Duration,
    deadline: Instant,
) -> Result<i64, ActionError> {
    steps.checkpoint()?;
    let (workspace, folder) = steps.resolve(directory)?;
    if !inside(&workspace, &folder) {
        return Err(unavailable());
    }
    let remaining = deadline.saturating_duration_since(Instant::now());
    let limit = per_command.min(remaining);
    let began = Instant::now();
    let ran = if limit.is_zero() {
        TimedRun::Deadline(Vec::new())
    } else {
        steps.run_limited(&folder, &result.record.command, limit)?
    };
    result.record.seconds = began.elapsed().as_secs_f64();
    steps.checkpoint()?;
    let after = steps
        .read()?
        .drift(order.candidate_commit.as_str(), order.branch.as_deref());
    let (code, output) = match ran {
        TimedRun::Exited(code, output) => (Some(code), output),
        TimedRun::Deadline(mut output) => {
            let reason = if remaining <= per_command {
                "60-minute total limit for command deliverables"
            } else {
                "15-minute per-command limit"
            };
            output.extend_from_slice(format!("\nTimed out at the {reason}.\n").as_bytes());
            (None, output)
        }
    };
    result.record.exit_code = code;
    let verdict = finish(code.unwrap_or(1), output, None, &after, Vec::new());
    result.output = verdict.output;
    result.record.status = if verdict.exit_code == 0 {
        CommandStatus::Passed
    } else {
        CommandStatus::Failed
    };
    Ok(verdict.exit_code)
}

fn check_candidate(steps: &dyn Steps, order: &Check) -> Result<Checked, ActionError> {
    let deadline = Instant::now() + TIMEOUT;
    let branch = branch(order)?;
    let commit = order.candidate_commit.as_str();
    let (workspace, folder) = steps.resolve(&order.application)?;
    if !inside(&workspace, &folder) {
        return Err(unavailable());
    }
    let drift = steps.read()?.drift(commit, branch);
    if !drift.is_empty() {
        let text = format!("{BEFORE_HEADING}\n{}\n", drift.join("\n"));
        return Ok(Checked {
            objective_results: vec![],
            project_exit_code: None,
            deliverables: Vec::new(),
            exit_code: 1,
            output: output_text(text.as_bytes()),
            report: None,
        });
    }
    if let Some(round) = &order.merge_round
        && (order.candidate_commit == round.head
            || !steps.merged(round, &order.candidate_commit)?)
    {
        return Ok(Checked {
            objective_results: vec![],
            project_exit_code: None,
            deliverables: Vec::new(),
            exit_code: 1,
            output: MERGE_ROUND_REFUSED.into(),
            report: None,
        });
    }
    steps.checkpoint()?;
    let (mut exit_code, output, report) = match &order.command {
        Some(command) => run_command(steps, &folder, command, deadline)?,
        None => (0, Vec::new(), None),
    };
    let mut results = Vec::with_capacity(order.objectives.len());
    for objective in &order.objectives {
        steps.checkpoint()?;
        if order.command.is_some() || !results.is_empty() {
            let drift = steps.read()?.drift(commit, branch);
            if !drift.is_empty() {
                return Ok(finish(exit_code, output, report, &drift, results));
            }
        }
        let directory = objective.directory.as_deref().unwrap_or(".");
        if directory.is_empty()
            || directory.starts_with('/')
            || directory.split('/').any(|part| part == "..")
            || directory.contains(char::is_control)
            || directory.contains(['\\', ':'])
        {
            return Err(unavailable());
        }
        let (root, cwd) = steps.resolve(&format!("./{directory}"))?;
        if workspace != root || !inside(&workspace, &cwd) {
            return Err(unavailable());
        }
        steps.checkpoint()?;
        let started = Instant::now();
        let (code, raw) = steps.run(&cwd, &objective.command, remaining(deadline)?)?;
        let seconds = started.elapsed().as_secs_f64();
        results.push(ObjectiveResult {
            id: objective.id.clone(),
            status: ObjectiveStatus::from_exit(code),
            exit_code: code,
            output: orbit_redact::redact_tail_bytes(
                &String::from_utf8_lossy(&raw),
                OBJECTIVE_OUTPUT_BYTES,
            ),
            seconds,
        });
        if exit_code == 0 {
            exit_code = code;
        }
    }
    steps.checkpoint()?;
    let after = steps.read()?.drift(commit, branch);
    remaining(deadline)?;
    Ok(finish(exit_code, output, report, &after, results))
}

/// The answer: the command's status, output and report, failed and with what changed appended when it left the
/// checkout changed. A setup-failure report keeps its status: the setup failure, not the change, is the verdict.
fn finish(
    mut exit_code: i64,
    mut output: Vec<u8>,
    report: Option<CheckReport>,
    after: &[String],
    objective_results: Vec<ObjectiveResult>,
) -> Checked {
    let setup_failure = report
        .as_ref()
        .filter(|report| report.is_setup_failure(exit_code));
    if !after.is_empty() {
        let heading = if exit_code == 0 {
            exit_code = 1;
            AFTER_PASS_HEADING
        } else {
            AFTER_FAIL_HEADING
        };
        output.extend(format!("\n{heading}\n{}\n", after.join("\n")).into_bytes());
    }
    if let Some(report) = setup_failure {
        exit_code = report.exit_code;
    }
    // A report that no longer agrees with the answer's status says nothing the Gateway may act on.
    let report = report.filter(|report| report.exit_code == exit_code);
    Checked {
        objective_results,
        project_exit_code: None,
        deliverables: Vec::new(),
        exit_code,
        output: output_text(&output),
        report,
    }
}

/// Whether the physical `folder` is `workspace` or inside it.
pub fn inside(workspace: &str, folder: &str) -> bool {
    folder == workspace
        || folder
            .strip_prefix(workspace)
            .is_some_and(|rest| rest.starts_with('/'))
}

/// The two physical paths [`RESOLVE`] printed.
pub fn resolved(stdout: &[u8]) -> Option<(String, String)> {
    let text = std::str::from_utf8(stdout).ok()?;
    let mut lines = text.strip_suffix('\n')?.split('\n');
    match (lines.next(), lines.next(), lines.next()) {
        (Some(workspace), Some(folder), None)
            if workspace.starts_with('/') && folder.starts_with('/') =>
        {
            Some((workspace.to_owned(), folder.to_owned()))
        }
        _ => None,
    }
}

/// The error for an application folder that is missing, cannot be entered, or lies outside the workspace.
pub fn unavailable() -> ActionError {
    ActionError::coded(
        "instance.check_candidate_unavailable",
        "The application folder is missing, cannot be entered, or lies outside the task checkout.",
    )
}

/// `bytes`' last [`OUTPUT_BYTES`] as text, still at most [`OUTPUT_BYTES`] once a character the cut split becomes
/// U+FFFD: the front gives way, to the next character boundary.
pub fn output_text(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(&bytes[bytes.len().saturating_sub(OUTPUT_BYTES)..]);
    let mut start = text.len().saturating_sub(OUTPUT_BYTES);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    text[start..].to_owned()
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use orbit_proto::ActionError;
    use orbit_proto::instance_check::{Check, Checked, Commit, MergeRound};
    use orbit_proto::instance_check::{CheckStatus, REPORT_BYTES};
    use serde_json::json;
    use std::time::Duration;

    use super::{
        AFTER_FAIL_HEADING, AFTER_PASS_HEADING, BEFORE_HEADING, Checkout, MERGE_ROUND_REFUSED,
        OUTPUT_BYTES, Steps, check, inside, output_text, resolved,
    };

    const HEAD: &str = "0123456789abcdef0123456789abcdef01234567";

    fn clean() -> Checkout {
        Checkout {
            head: Some(HEAD.into()),
            branch: Some("task/7".into()),
            ..Checkout::default()
        }
    }

    /// Steps that answer as told and record what ran.
    struct Fake {
        folder: (String, String),
        reads: RefCell<Vec<Checkout>>,
        merged: Result<bool, &'static str>,
        ran: Result<(i64, Vec<u8>), &'static str>,
        calls: RefCell<Vec<&'static str>>,
        /// The commands that ran.
        commands: RefCell<Vec<String>>,
        limited: RefCell<Vec<(String, String, Duration)>>,
        /// The report file the platform provides, and what the command leaves in it.
        report: Option<(&'static str, Vec<u8>)>,
        /// The report files still on disk.
        files: RefCell<Vec<String>>,
    }

    impl Fake {
        fn new(before: Checkout, after: Checkout) -> Self {
            Self {
                folder: ("/srv/workspace".into(), "/srv/workspace/app".into()),
                reads: RefCell::new(vec![after, before]),
                merged: Ok(true),
                ran: Ok((0, b"ok\n".to_vec())),
                calls: RefCell::default(),
                commands: RefCell::default(),
                limited: RefCell::default(),
                report: None,
                files: RefCell::default(),
            }
        }
    }

    impl Steps for Fake {
        fn resolve(&self, application: &str) -> Result<(String, String), ActionError> {
            self.calls.borrow_mut().push("resolve");
            if application.starts_with('/') {
                Ok(self.folder.clone())
            } else {
                Ok((
                    self.folder.0.clone(),
                    format!("{}/{}", self.folder.0, application.trim_start_matches("./")),
                ))
            }
        }
        fn read(&self) -> Result<Checkout, ActionError> {
            self.calls.borrow_mut().push("read");
            self.reads
                .borrow_mut()
                .pop()
                .ok_or_else(|| ActionError::coded("git.read_failed", "unreadable"))
        }
        fn merged(&self, _: &MergeRound, _: &Commit) -> Result<bool, ActionError> {
            self.calls.borrow_mut().push("merged");
            self.merged
                .map_err(|code| ActionError::coded(code, "merged"))
        }
        fn run(
            &self,
            folder: &str,
            command: &str,
            _: std::time::Duration,
        ) -> Result<(i64, Vec<u8>), ActionError> {
            assert_eq!(folder, self.folder.1);
            self.calls.borrow_mut().push("run");
            self.commands.borrow_mut().push(command.to_owned());
            self.ran
                .clone()
                .map_err(|code| ActionError::coded(code, "run"))
        }
        fn run_limited(
            &self,
            folder: &str,
            command: &str,
            limit: Duration,
        ) -> Result<super::TimedRun, ActionError> {
            self.calls.borrow_mut().push("limited");
            self.limited
                .borrow_mut()
                .push((folder.into(), command.into(), limit));
            Ok(match command {
                "slow" => super::TimedRun::Deadline(b"started".to_vec()),
                "bad" => super::TimedRun::Exited(7, b"failed".to_vec()),
                "exit 124" => super::TimedRun::Exited(124, Vec::new()),
                _ => super::TimedRun::Exited(0, b"passed".to_vec()),
            })
        }
        fn report_file(&self) -> Result<Option<String>, ActionError> {
            self.calls.borrow_mut().push("report_file");
            Ok(self.report.as_ref().map(|(path, _)| {
                self.files.borrow_mut().push((*path).to_owned());
                (*path).to_owned()
            }))
        }
        fn read_report(&self, path: &str) -> Option<Vec<u8>> {
            self.calls.borrow_mut().push("read_report");
            let (expected, raw) = self.report.as_ref()?;
            assert_eq!(path, *expected);
            Some(raw.clone())
        }
        fn remove_report(&self, path: &str) {
            self.calls.borrow_mut().push("remove_report");
            self.files.borrow_mut().retain(|file| file != path);
        }
    }

    fn report_json(status: &str, exit_code: i64) -> Vec<u8> {
        serde_json::to_vec(&json!({
            "head": HEAD,
            "status": status,
            "exit_code": exit_code,
            "failures": {"check": 0, "setup": i64::from(status == "setup_failure")},
            "steps": [{"group": "task-check", "step": "setup", "result": "failed", "failure": "setup",
                       "message": "cannot start cargo: SECRET=hunter2", "command": "cargo test"}],
        }))
        .unwrap()
    }

    fn reporting(command: &str, ran: (i64, &[u8]), raw: Vec<u8>) -> (Fake, Check) {
        let mut fake = Fake::new(clean(), clean());
        fake.ran = Ok((ran.0, ran.1.to_vec()));
        fake.report = Some(("/tmp/orbit-check-report.abc", raw));
        let mut order = order(None);
        order.command = Some(command.into());
        (fake, order)
    }

    fn order(branch: Option<&str>) -> Check {
        serde_json::from_value(json!({
            "instance_id": 7,
            "candidate_commit": HEAD,
            "application": "/srv/workspace/app",
            "command": "true",
            "branch": branch,
        }))
        .unwrap()
    }

    fn checked(fake: &Fake, order: &Check) -> Checked {
        check(fake, order).unwrap()
    }

    fn delivery(commands: &[&str]) -> (Fake, Check) {
        let fake = Fake::new(clean(), clean());
        let mut order = order(Some("task/7"));
        for (i, command) in commands.iter().enumerate() {
            order
                .deliverables
                .push(orbit_proto::instance_check::Command {
                    id: format!("cmd-{i}"),
                    command: (*command).into(),
                    directory: format!("dir-{i}"),
                    covered: false,
                });
            fake.reads.borrow_mut().push(clean());
        }
        (fake, order)
    }

    #[test]
    fn deliverable_run_follows_project_check_in_declared_directory() {
        let (fake, order) = delivery(&["first", "second"]);
        let answer = checked(&fake, &order);
        assert!(answer.answers(&order.deliverables));
        assert_eq!(answer.exit_code, 0);
        assert_eq!(answer.deliverables[1].output, "passed");
        let ran = fake.limited.borrow();
        assert_eq!(ran[0].0, "/srv/workspace/dir-0");
        assert_eq!(ran[1].0, "/srv/workspace/dir-1");
        assert_eq!((ran[0].1.as_str(), ran[1].1.as_str()), ("first", "second"));
        assert_eq!(
            *fake.calls.borrow(),
            [
                "resolve",
                "read",
                "report_file",
                "run",
                "read",
                "resolve",
                "limited",
                "read",
                "resolve",
                "limited",
                "read"
            ]
        );
    }

    #[test]
    fn deliverable_run_stops_at_first_failure() {
        let (mut fake, mut order) = delivery(&["covered", "bad", "unused"]);
        order.deliverables[0].covered = true;
        fake.report = Some(("/tmp/orbit-check-report.abc", report_json("passed", 0)));
        let answer = checked(&fake, &order);
        assert!(answer.answers(&order.deliverables));
        assert_eq!(answer.project_exit_code, Some(0));
        assert_eq!(answer.exit_code, 7);
        assert_eq!(answer.report.unwrap().status, CheckStatus::Passed);
        assert_eq!(
            answer.deliverables[0].record.status,
            super::CommandStatus::Covered
        );
        assert_eq!(
            answer.deliverables[2].record.status,
            super::CommandStatus::NotRun
        );
        assert_eq!(fake.limited.borrow().len(), 1);
    }

    #[test]
    fn deliverable_run_skipped_when_project_check_fails() {
        let (mut fake, order) = delivery(&["unused"]);
        fake.ran = Ok((2, Vec::new()));
        let answer = checked(&fake, &order);
        assert!(answer.answers(&order.deliverables));
        assert_eq!(answer.exit_code, 2);
        assert!(fake.limited.borrow().is_empty());
    }

    #[test]
    fn deliverable_run_dirty_tree_names_changed_files() {
        let (fake, order) = delivery(&["ok"]);
        fake.reads.borrow_mut()[0] = Checkout {
            changed: 1,
            paths: vec!["modified: lib.rs".into()],
            ..clean()
        };
        let answer = checked(&fake, &order);
        assert!(answer.answers(&order.deliverables));
        assert_eq!(answer.failed_command().unwrap().exit_code, Some(0));
        assert!(answer.deliverables[0].output.contains("modified: lib.rs"));
    }

    #[test]
    fn deliverable_run_timeout_fails_clearly() {
        for (per, total, reason) in [(1, 10, "15-minute per-command"), (10, 1, "60-minute total")] {
            let (fake, order) = delivery(&["slow", "unused"]);
            let answer = super::check_with_limits(
                &fake,
                &order,
                Duration::from_secs(per),
                Duration::from_secs(total),
            )
            .unwrap();
            assert!(answer.answers(&order.deliverables));
            assert!(answer.failed_command().unwrap().exit_code.is_none());
            assert!(answer.deliverables[0].output.contains(reason));
            assert!(fake.limited.borrow()[0].2 <= Duration::from_secs(1));
        }
    }

    #[test]
    fn deliverable_run_exit_124_is_not_a_timeout() {
        let (fake, order) = delivery(&["exit 124"]);
        let answer = checked(&fake, &order);
        assert_eq!(answer.failed_command().unwrap().exit_code, Some(124));
        assert!(!answer.deliverables[0].output.contains("Timed out"));
    }

    #[test]
    fn a_clean_checkout_runs_the_command_and_keeps_its_status_and_output() {
        let fake = Fake::new(clean(), clean());
        let answer = checked(&fake, &order(Some("task/7")));
        assert_eq!((answer.exit_code, answer.output.as_str()), (0, "ok\n"));
        assert_eq!(
            *fake.calls.borrow(),
            ["resolve", "read", "report_file", "run", "read"]
        );
        let mut failing = Fake::new(clean(), clean());
        failing.ran = Ok((124, b"slow\n".to_vec()));
        assert_eq!(checked(&failing, &order(None)).exit_code, 124);
        // No command: the checkout is verified twice and nothing runs.
        let fake = Fake::new(clean(), clean());
        let mut quiet = order(None);
        quiet.command = None;
        assert_eq!(checked(&fake, &quiet).exit_code, 0);
        assert!(!fake.calls.borrow().contains(&"run"));
    }

    #[test]
    fn a_differing_checkout_is_a_failed_check_that_says_how_and_runs_nothing() {
        let mut other = clean();
        other.branch = Some("other".into());
        other.head = Some("f".repeat(40));
        other.changed = 23;
        other.paths = (0..21).map(|n| format!("untracked: f{n}")).collect();
        let fake = Fake::new(other, clean());
        let answer = checked(&fake, &order(Some("task/7")));
        assert_eq!(answer.exit_code, 1);
        let expected = format!(
            "{BEFORE_HEADING}\nexpected branch 'task/7', got 'other'\nexpected HEAD {HEAD}, got {}\n\
             the work tree has 23 uncommitted or untracked paths:\n{}\n... and 3 more\n",
            "f".repeat(40),
            (0..20)
                .map(|n| format!("untracked: f{n}"))
                .collect::<Vec<_>>()
                .join("\n"),
        );
        assert_eq!(answer.output, expected);
        assert_eq!(*fake.calls.borrow(), ["resolve", "read"]);

        let mut detached = clean();
        detached.branch = None;
        let answer = checked(
            &Fake::new(detached.clone(), clean()),
            &order(Some("task/7")),
        );
        assert!(
            answer
                .output
                .contains("expected branch 'task/7', but HEAD is detached\n")
        );
        // Without a branch the order keeps the older contract.
        assert_eq!(
            checked(&Fake::new(detached, clean()), &order(None)).exit_code,
            0
        );
    }

    #[test]
    fn a_passing_command_that_changes_the_checkout_fails_and_a_failing_one_keeps_its_status() {
        let mut dirty = clean();
        dirty.changed = 1;
        dirty.paths = vec!["untracked: artifact".into()];
        let answer = checked(&Fake::new(clean(), dirty.clone()), &order(None));
        assert_eq!(answer.exit_code, 1);
        assert_eq!(
            answer.output,
            format!(
                "ok\n\n{AFTER_PASS_HEADING}\nthe work tree has 1 uncommitted or untracked paths:\nuntracked: artifact\n"
            )
        );
        let mut failing = Fake::new(clean(), dirty);
        failing.ran = Ok((7, b"boom\n".to_vec()));
        let answer = checked(&failing, &order(None));
        assert_eq!(answer.exit_code, 7);
        assert!(answer.output.contains(AFTER_FAIL_HEADING));
        let mut moved = clean();
        moved.branch = Some("elsewhere".into());
        let answer = checked(&Fake::new(clean(), moved), &order(Some("task/7")));
        assert_eq!(answer.exit_code, 1);
        assert!(
            answer
                .output
                .contains("expected branch 'task/7', got 'elsewhere'")
        );
    }

    #[test]
    fn host_failures_and_a_folder_outside_the_workspace_are_errors() {
        let mut outside = Fake::new(clean(), clean());
        outside.folder.1 = "/srv/workspace2/app".into();
        assert_eq!(
            check(&outside, &order(None)).unwrap_err().code(),
            "instance.check_candidate_unavailable"
        );
        // The second read failing (Git cannot read the checkout after the command) is an error, whatever the status.
        let unreadable = Fake::new(clean(), clean());
        unreadable.reads.borrow_mut().remove(0);
        assert_eq!(
            check(&unreadable, &order(None)).unwrap_err().code(),
            "git.read_failed"
        );
        let mut stopped = Fake::new(clean(), clean());
        stopped.ran = Err("instance.exec_failed");
        assert_eq!(
            check(&stopped, &order(None)).unwrap_err().code(),
            "instance.exec_failed"
        );
        let mut bad = order(None);
        bad.branch = Some("../x".into());
        assert_eq!(
            check(&Fake::new(clean(), clean()), &bad)
                .unwrap_err()
                .code(),
            "instance.check_input_invalid"
        );
    }

    #[test]
    fn a_merge_round_needs_both_parents_and_a_new_commit() {
        let mut round = order(None);
        round.merge_round = Some(
            serde_json::from_value(
                json!({"head": "a".repeat(40), "base": "b".repeat(40), "base_branch": "main"}),
            )
            .unwrap(),
        );
        assert_eq!(checked(&Fake::new(clean(), clean()), &round).exit_code, 0);
        let mut unmerged = Fake::new(clean(), clean());
        unmerged.merged = Ok(false);
        let answer = checked(&unmerged, &round);
        assert_eq!(
            (answer.exit_code, answer.output.as_str()),
            (1, MERGE_ROUND_REFUSED)
        );
        assert!(!unmerged.calls.borrow().contains(&"run"));
        let mut broken = Fake::new(clean(), clean());
        broken.merged = Err("git.read_failed");
        assert_eq!(
            check(&broken, &round).unwrap_err().code(),
            "git.read_failed"
        );
        let mut same = round;
        same.merge_round.as_mut().unwrap().head = Commit::parse(HEAD).unwrap();
        assert_eq!(checked(&Fake::new(clean(), clean()), &same).exit_code, 1);
    }

    #[test]
    fn folders_and_output_stay_within_their_bounds() {
        assert!(inside("/srv/workspace", "/srv/workspace"));
        assert!(inside("/srv/workspace", "/srv/workspace/app"));
        assert!(!inside("/srv/workspace", "/srv/workspace2"));
        assert!(!inside("/srv/workspace", "/srv"));
        assert_eq!(
            resolved(b"/a\n/a/b\n"),
            Some(("/a".to_owned(), "/a/b".to_owned()))
        );
        assert_eq!(resolved(b"/a\n"), None);
        assert_eq!(resolved(b"/a\nb\n"), None);
        // The cut leaves the second byte of `é`, which becomes the three-byte U+FFFD.
        let mut bytes = vec![0xc3, 0xa9];
        bytes.extend(std::iter::repeat_n(b'a', OUTPUT_BYTES - 1));
        assert_eq!(output_text(&bytes), "a".repeat(OUTPUT_BYTES - 1));
        // A flood keeps the drift after it.
        let mut dirty = clean();
        dirty.changed = 1;
        dirty.paths = vec!["untracked: artifact".into()];
        let mut flood = Fake::new(clean(), dirty);
        flood.ran = Ok((0, vec![b'a'; 1_000_000]));
        let answer = checked(&flood, &order(None));
        assert_eq!(answer.output.len(), OUTPUT_BYTES);
        assert!(answer.output.ends_with("untracked: artifact\n"));
    }

    #[test]
    fn report_paths_are_single_mktemp_names() {
        for suffix in ["../workspace", "1234567890/.", "12345678901\n", ""] {
            let raw = format!("/tmp/orbit-check-report.{suffix}\n");
            assert!(super::report_path(0, raw.into_bytes()).is_none());
        }
    }

    #[test]
    fn objective_check_preserves_setup_classification_and_propagates_launch_errors() {
        let (mut fake, mut order) = reporting(
            "monorepo/task-check.sh",
            (2, b"setup"),
            report_json("setup_failure", 2),
        );
        order.objectives =
            serde_json::from_value(json!([{"id":"test","command":"exit 2","directory":"app"}]))
                .unwrap();
        fake.reads.borrow_mut().push(clean());
        let reply = checked(&fake, &order);
        assert!(reply.report.unwrap().is_setup_failure(reply.exit_code));
        assert_eq!(reply.objective_results[0].exit_code, 2);
        assert_eq!(fake.commands.borrow()[1], "exit 2");

        order.command = None;
        for code in [
            "instance.exec_failed",
            "instance.exec_timeout",
            orbit_proto::rpc::CANCELLED,
        ] {
            fake.reads.borrow_mut().push(clean());
            fake.ran = Err(code);
            assert_eq!(check(&fake, &order).unwrap_err().code(), code);
        }
    }

    #[test]
    fn task_check_reads_bounded_report_and_cleans_temp_file() {
        for command in ["monorepo/task-check.sh", "./monorepo/task-check.sh"] {
            let (fake, order) = reporting(
                command,
                (2, b"setup failed\n"),
                report_json("setup_failure", 2),
            );
            let answer = checked(&fake, &order);
            assert_eq!(answer.exit_code, 2);
            let report = answer.report.expect("the report");
            assert_eq!(report.status, CheckStatus::SetupFailure);
            assert_eq!(report.failures.setup, 1);
            assert_eq!(report.steps.len(), 1);
            let wire = serde_json::to_string(&report).unwrap();
            assert!(
                !wire.contains("hunter2") && !wire.contains("cargo test"),
                "{wire}"
            );
            assert_eq!(
                *fake.commands.borrow(),
                [format!(
                    "export ORBIT_CHECK_REPORT_PATH='/tmp/orbit-check-report.abc'\n{command} --report '/tmp/orbit-check-report.abc'"
                )]
            );
            assert!(fake.files.borrow().is_empty(), "the report file is removed");
        }
        // An oversized, unreadable or disagreeing report is dropped, and the file still goes.
        for (raw, code) in [
            (vec![b' '; REPORT_BYTES + 1], 2),
            (b"{".to_vec(), 2),
            (report_json("setup_failure", 2), 1),
        ] {
            let (fake, order) = reporting("monorepo/task-check.sh", (code, b""), raw);
            let answer = checked(&fake, &order);
            assert_eq!((answer.exit_code, answer.report), (code, None));
            assert!(fake.files.borrow().is_empty());
        }
        // A run the host could not finish is an error, and the file still goes.
        let (mut fake, order) = reporting("monorepo/task-check.sh", (0, b""), Vec::new());
        fake.ran = Err("instance.exec_failed");
        assert_eq!(
            check(&fake, &order).unwrap_err().code(),
            "instance.exec_failed"
        );
        assert!(fake.files.borrow().is_empty());
        assert!(!fake.calls.borrow().contains(&"read_report"));
    }

    #[test]
    fn task_check_leaves_arbitrary_commands_unchanged_without_report_flag() {
        for command in [
            "true",
            "cargo test",
            "monorepo/task-check.sh --plan",
            "monorepo/task-check.sh --report x.json",
            "cd .. && monorepo/task-check.sh",
            "bash monorepo/task-check.sh",
        ] {
            let (fake, order) = reporting(command, (2, b"usage\n"), Vec::new());
            let answer = checked(&fake, &order);
            assert_eq!((answer.exit_code, answer.report), (2, None), "{command}");
            assert_eq!(
                *fake.commands.borrow(),
                [format!(
                    "export ORBIT_CHECK_REPORT_PATH='/tmp/orbit-check-report.abc'\n{command}"
                )]
            );
            assert!(fake.files.borrow().is_empty());
        }
        // A platform with no report file runs the script as configured.
        let mut fake = Fake::new(clean(), clean());
        fake.ran = Ok((2, Vec::new()));
        let mut order = order(None);
        order.command = Some("monorepo/task-check.sh".into());
        let answer = checked(&fake, &order);
        assert_eq!((answer.exit_code, answer.report), (2, None));
        assert_eq!(*fake.commands.borrow(), ["monorepo/task-check.sh"]);
    }

    #[test]
    fn setup_failure_report_wins_over_exit_code_rewrite() {
        let mut dirty = clean();
        dirty.changed = 1;
        dirty.paths = vec!["untracked: target-cache".into()];
        let (mut fake, order) = reporting(
            "monorepo/task-check.sh",
            (2, b"no toolchain\n"),
            report_json("setup_failure", 2),
        );
        fake.reads = RefCell::new(vec![dirty.clone(), clean()]);
        let answer = checked(&fake, &order);
        assert_eq!(answer.exit_code, 2, "the setup failure stays the verdict");
        assert!(answer.report.as_ref().unwrap().is_setup_failure(2));
        assert!(answer.output.contains(AFTER_FAIL_HEADING));

        // A passing report whose run changed the checkout fails as before, and its report no longer applies.
        let (mut fake, order) = reporting(
            "monorepo/task-check.sh",
            (0, b"ok\n"),
            report_json("passed", 0),
        );
        fake.reads = RefCell::new(vec![dirty, clean()]);
        let answer = checked(&fake, &order);
        assert_eq!((answer.exit_code, answer.report), (1, None));
        assert!(answer.output.contains(AFTER_PASS_HEADING));

        // A refusal before the command ran carries no report: an ordinary failure.
        let mut other = clean();
        other.head = Some("f".repeat(40));
        let (mut fake, order) = reporting(
            "monorepo/task-check.sh",
            (2, b""),
            report_json("setup_failure", 2),
        );
        fake.reads = RefCell::new(vec![clean(), other]);
        let answer = checked(&fake, &order);
        assert_eq!((answer.exit_code, answer.report), (1, None));
        assert!(fake.commands.borrow().is_empty());
    }
}

#[cfg(test)]
mod objective_tests {
    use super::*;
    use serde_json::json;
    use std::{fs, process::Command};

    struct Local(tempfile::TempDir);

    impl Local {
        fn git(&self, args: &[&str]) -> String {
            let out = Command::new("git")
                .current_dir(self.0.path())
                .args([
                    "-c",
                    "user.name=Tester",
                    "-c",
                    "user.email=test@example.test",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success());
            String::from_utf8(out.stdout).unwrap().trim().to_owned()
        }

        fn repository() -> Self {
            let local = Self(tempfile::tempdir().unwrap());
            local.git(&["init", "-q", "-b", "task"]);
            fs::create_dir(local.0.path().join("app")).unwrap();
            fs::write(local.0.path().join("app/version"), "one").unwrap();
            std::os::unix::fs::symlink("..", local.0.path().join("outside")).unwrap();
            local.git(&["add", "."]);
            local.git(&["commit", "-qm", "base"]);
            local
        }

        fn order(&self, command: Option<&str>, objectives: serde_json::Value) -> Check {
            serde_json::from_value(json!({
                "instance_id":1, "candidate_commit":self.git(&["rev-parse","HEAD"]),
                "branch":"task","application":"app","command":command,"objectives":objectives
            }))
            .unwrap()
        }
    }

    impl Steps for Local {
        fn resolve(&self, directory: &str) -> Result<(String, String), ActionError> {
            let out = Command::new("bash")
                .args(["-ec", RESOLVE, "resolve"])
                .arg(self.0.path())
                .arg(directory)
                .output()
                .unwrap();
            resolved(&out.stdout).ok_or_else(unavailable)
        }

        fn read(&self) -> Result<Checkout, ActionError> {
            Ok(Checkout {
                head: Some(self.git(&["rev-parse", "HEAD"])),
                branch: Some(self.git(&["branch", "--show-current"])),
                changed: self.git(&["status", "--porcelain"]).lines().count(),
                paths: vec![],
            })
        }

        fn merged(&self, _: &MergeRound, _: &Commit) -> Result<bool, ActionError> {
            unreachable!()
        }

        fn run(
            &self,
            folder: &str,
            command: &str,
            timeout: Duration,
        ) -> Result<(i64, Vec<u8>), ActionError> {
            assert!(timeout <= TIMEOUT);
            let out = Command::new("bash")
                .current_dir(folder)
                .args(["-ec", command])
                .output()
                .unwrap();
            Ok((i64::from(out.status.code().unwrap()), out.stdout))
        }

        fn run_limited(
            &self,
            folder: &str,
            command: &str,
            limit: Duration,
        ) -> Result<TimedRun, ActionError> {
            let (code, output) = self.run(folder, command, limit)?;
            Ok(TimedRun::Exited(code, output))
        }
    }

    #[test]
    fn objective_check_runs_once_in_order_and_keeps_distinct_safe_tails() {
        for (project, expected, trace) in [
            (None, 7, "ab"),
            (Some("printf p >> ../.git/trace"), 7, "pab"),
            (Some("exit 4"), 4, "ab"),
        ] {
            let local = Local::repository();
            let order = local.order(project, json!([
                {"id":"z","directory":"app","command":"test -f version; printf a >> ../.git/trace; printf '%05000d\\nTOKEN=synthetic-value\\nfailed' 0; exit 7"},
                {"id":"a","command":"printf b >> .git/trace; cat .git/trace"}
            ]));
            let answer = check(&local, &order).unwrap();
            assert_eq!(answer.exit_code, expected);
            let [first, second] = answer.objective_results.as_slice() else {
                panic!("expected two runs")
            };
            assert_eq!(
                (first.id.as_str(), first.status, first.exit_code),
                ("z", ObjectiveStatus::Failed, 7)
            );
            assert!(first.output.len() <= OBJECTIVE_OUTPUT_BYTES);
            assert!(first.output.contains("[REDACTED]") && first.output.ends_with("failed"));
            assert!(!first.output.contains("synthetic-value"));
            assert_eq!(
                (second.id.as_str(), second.status, second.output.as_str()),
                ("a", ObjectiveStatus::Passed, trace)
            );
            assert!(first.seconds > 0.0 && second.seconds > 0.0);
        }
    }

    #[test]
    fn objective_check_rejects_escape_and_drift() {
        let local = Local::repository();
        for directory in ["..", "/", "outside", "missing"] {
            let order = local.order(
                None,
                json!([{"id":"x","directory":directory,"command":"true"}]),
            );
            assert_eq!(
                check(&local, &order).unwrap_err().code(),
                "instance.check_candidate_unavailable"
            );
        }
        let order = local.order(None, json!([{"id":"x","command":"echo two > app/version"}]));
        let changed = check(&local, &order).unwrap();
        assert_ne!(changed.exit_code, 0);
        assert!(changed.output.contains(AFTER_PASS_HEADING));
        let refused = check(&local, &order).unwrap();
        assert!(refused.objective_results.is_empty() && refused.output.contains(BEFORE_HEADING));
    }
}
