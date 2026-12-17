//! `instance.check` as plain stages, shared by the Linux executor (`executor/instance/check.rs`) and the macOS one
//! (`macos/vmpal/check.rs`), which each provide the [`Steps`]:
//!
//! 1. Resolve the workspace and the application folder physically; the folder must be inside the workspace.
//! 2. Read the checkout: the delivery's commit at HEAD, on its branch when the order names one, with a clean work tree.
//! 3. On a merge round, the candidate must be a new commit holding both the prior PR head and the pinned base.
//! 4. Run the Project command, if any, as the task agent's account.
//! 5. Read the checkout again: a command that exited 0 but changed it fails the check.
//!
//! A checkout that differs is the task agent's to fix: a failed check (`exit_code: 1`) that says what differs. A step that
//! cannot run or read (no repository, Git or the host failing, a missing application folder) is an error, so the Gateway
//! does not ask the task agent to repair the host.

use orbit_proto::ActionError;
use orbit_proto::instance_check::{Check, Checked, Commit, MergeRound};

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
    fn run(&self, folder: &str, command: &str) -> Result<(i64, Vec<u8>), ActionError>;
    /// Stops when the order was cancelled.
    fn checkpoint(&self) -> Result<(), ActionError> {
        Ok(())
    }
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

/// Runs the stages for `order`.
///
/// # Errors
/// What a step answers, and `instance.check_candidate_unavailable` for an application folder outside the workspace.
pub fn check(steps: &dyn Steps, order: &Check) -> Result<Checked, ActionError> {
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
            exit_code: 1,
            output: output_text(text.as_bytes()),
        });
    }
    if let Some(round) = &order.merge_round
        && (order.candidate_commit == round.head
            || !steps.merged(round, &order.candidate_commit)?)
    {
        return Ok(Checked {
            exit_code: 1,
            output: MERGE_ROUND_REFUSED.into(),
        });
    }
    steps.checkpoint()?;
    let (exit_code, output) = match &order.command {
        Some(command) => steps.run(&folder, command)?,
        None => (0, Vec::new()),
    };
    steps.checkpoint()?;
    let after = steps.read()?.drift(commit, branch);
    Ok(finish(exit_code, output, &after))
}

/// The answer: the command's status and output, failed and with what changed appended when it left the checkout
/// changed.
fn finish(mut exit_code: i64, mut output: Vec<u8>, after: &[String]) -> Checked {
    if !after.is_empty() {
        let heading = if exit_code == 0 {
            exit_code = 1;
            AFTER_PASS_HEADING
        } else {
            AFTER_FAIL_HEADING
        };
        output.extend(format!("\n{heading}\n{}\n", after.join("\n")).into_bytes());
    }
    Checked {
        exit_code,
        output: output_text(&output),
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
    use serde_json::json;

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
    }

    impl Fake {
        fn new(before: Checkout, after: Checkout) -> Self {
            Self {
                folder: ("/srv/workspace".into(), "/srv/workspace/app".into()),
                reads: RefCell::new(vec![after, before]),
                merged: Ok(true),
                ran: Ok((0, b"ok\n".to_vec())),
                calls: RefCell::default(),
            }
        }
    }

    impl Steps for Fake {
        fn resolve(&self, _: &str) -> Result<(String, String), ActionError> {
            self.calls.borrow_mut().push("resolve");
            Ok(self.folder.clone())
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
        fn run(&self, folder: &str, _: &str) -> Result<(i64, Vec<u8>), ActionError> {
            assert_eq!(folder, self.folder.1);
            self.calls.borrow_mut().push("run");
            self.ran
                .clone()
                .map_err(|code| ActionError::coded(code, "run"))
        }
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

    #[test]
    fn a_clean_checkout_runs_the_command_and_keeps_its_status_and_output() {
        let fake = Fake::new(clean(), clean());
        let answer = checked(&fake, &order(Some("task/7")));
        assert_eq!((answer.exit_code, answer.output.as_str()), (0, "ok\n"));
        assert_eq!(*fake.calls.borrow(), ["resolve", "read", "run", "read"]);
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
}
