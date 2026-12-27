//! A real Git repository in place of GitHub's, and an approved task pull request on it, for the tests that carry an
//! approval over a clean update from `main`.

use std::path::Path;

use super::reconcile::auto_merge_project;
use super::*;

/// The remote's work tree: `main`, and the task branch with two approved commits.
pub(super) struct Remote {
    scratch: tempfile::TempDir,
    pub(super) base: &'static str,
    pub(super) approved: &'static str,
}

impl Remote {
    pub(super) fn new() -> Self {
        let mut remote = Self {
            scratch: tempfile::tempdir().unwrap(),
            base: "",
            approved: "",
        };
        remote.git(&["init", "-q"]);
        remote.base = remote.commit("code", &Self::code("", ""));
        remote.git(&["checkout", "-qb", BRANCH]);
        remote.commit("code", &Self::code("", "thirty\n"));
        remote.approved = remote.commit("added", "added\n");
        remote.advance("first\n");
        remote
    }

    fn code(top: &str, bottom: &str) -> String {
        let lines: String = (1..30).map(|n| format!("line {n}\n")).collect();
        format!("{top}{lines}{bottom}")
    }

    pub(super) fn path(&self) -> &Path {
        self.scratch.path()
    }

    /// Runs Git and answers its output, kept for the whole test run as the fixtures' commits are.
    pub(super) fn git(&self, args: &[&str]) -> &'static str {
        let output = std::process::Command::new("git")
            .current_dir(self.path())
            .env_clear()
            .env("HOME", self.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args([
                "-c",
                "user.name=Orbit",
                "-c",
                "user.email=orbit@example.invalid",
            ])
            .args([
                "-c",
                "init.defaultBranch=main",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "git {args:?}: {output:?}");
        String::from_utf8(output.stdout)
            .unwrap()
            .trim()
            .to_owned()
            .leak()
    }

    pub(super) fn head(&self) -> &'static str {
        self.git(&["rev-parse", "HEAD"])
    }

    pub(super) fn commit(&self, name: &str, text: &str) -> &'static str {
        std::fs::write(self.path().join(name), text).unwrap();
        self.git(&["add", "-A"]);
        self.git(&["commit", "-q", "-m", name]);
        self.head()
    }

    /// `main` moves on, above the lines the task changed.
    pub(super) fn advance(&self, top: &str) {
        self.git(&["checkout", "-q", "main"]);
        self.commit("code", &Self::code(top, ""));
        self.git(&["checkout", "-q", BRANCH]);
    }

    /// The task branch with `main` merged into it, as GitHub's "Update branch" does.
    pub(super) fn merge(&self) -> &'static str {
        self.git(&["merge", "-q", "--no-edit", "main"]);
        self.head()
    }

    /// The task branch rebased on `main`.
    pub(super) fn rebase(&self) -> &'static str {
        self.git(&["rebase", "-q", "main"]);
        self.head()
    }
}

/// The approved head published as pull request 61 and waiting on it, with a reviewer receipt that says what it assessed.
/// CI passed on it.
pub(super) async fn approved(s: &TestState, github: &MockGitHub, remote: &Remote) -> i64 {
    let project = auto_merge_project(s).await;
    let (task, instance) = task(project, BRANCH, SERVING_NODE).await;
    instances::set_container(
        instance,
        "task",
        "10.44.0.42",
        BRANCH,
        remote.base,
        Utc::now(),
    )
    .await
    .unwrap();
    publication(task, 61, remote.approved).await;
    // `task` recorded approvals of other heads. The latest review is the one of the published head.
    approve(task, remote.approved).await;
    assessed(task, remote.base).await;
    db::sql("INSERT INTO task_workflows (task_id, state) VALUES (?1, ?2)")
        .unwrap()
        .bind(task)
        .bind(json!({"step": {"Approved": remote.approved}}).to_string())
        .statement()
        .await
        .unwrap();
    let mut pull = pull_json(61, BRANCH);
    pull["mergeable"] = json!(true);
    let mut github = github.lock().unwrap();
    github.pulls.insert(61, pull);
    github.no_merge_queue = true;
    drop(github);
    task
}

/// Records what the task's reviews assessed, as the Hub does with each receipt: its objectives without their progress,
/// and the base they compared with.
pub(super) async fn assessed(task: i64, base: &str) {
    use sha2::{Digest as _, Sha256};
    let text = db::sql("SELECT objectives FROM tasks WHERE id = ?1")
        .unwrap()
        .bind(task)
        .scalar::<String>()
        .await
        .unwrap()
        .unwrap();
    let mut items: Vec<orbit_hub_operations::task::TaskObjective> =
        serde_json::from_str(&text).unwrap();
    for item in &mut items {
        item.checked = false;
    }
    let digest = Sha256::digest(serde_json::to_string(&items).unwrap());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    db::sql(
        "UPDATE task_handoffs SET objectives_sha256 = ?2, assessed_base = ?3 WHERE task_id = ?1 AND kind = 'review'",
    )
    .unwrap()
    .bind(task)
    .bind(hex)
    .bind(base)
    .statement()
    .await
    .unwrap();
}

/// GitHub shows `head` on pull request 61, with CI on it in state `ci`.
pub(super) fn show(github: &MockGitHub, head: &'static str, ci: &'static str) {
    let mut github = github.lock().unwrap();
    github.known.insert(head, ci);
    github.pulls.get_mut(&61).unwrap()["head"]["sha"] = json!(head);
}

/// Each head the task's approval was compared with, in order: its kind, or why it was refused.
pub(super) async fn carries(task: i64) -> Vec<(String, String)> {
    db::sql("SELECT candidate_head, coalesce(kind, refusal) FROM task_approval_carries WHERE task_id = ?1 ORDER BY id")
        .unwrap()
        .bind(task)
        .select()
        .await
        .unwrap()
        .iter()
        .map(|row| (row.try_get(0).unwrap(), row.try_get(1).unwrap()))
        .collect()
}

/// The head Tasks has published and the one its workflow approves.
pub(super) async fn standing(task: i64) -> (String, String) {
    let row = db::sql(
        "SELECT json_extract(p.pull_request, '$.commit'), json_extract(w.state, '$.step.Approved')
         FROM task_publications p JOIN task_workflows w ON w.task_id = p.task_id WHERE p.task_id = ?1",
    )
    .unwrap()
    .bind(task)
    .select_one()
    .await
    .unwrap()
    .unwrap();
    (row.try_get(0).unwrap(), row.try_get(1).unwrap())
}

pub(super) async fn reviews(task: i64) -> i64 {
    db::sql("SELECT count(*) FROM task_handoffs WHERE task_id = ?1 AND kind = 'review'")
        .unwrap()
        .bind(task)
        .scalar::<i64>()
        .await
        .unwrap()
        .unwrap()
}

/// The task's objective needs hosted CI, and its reviews assessed it so.
pub(super) async fn needs_hosted_ci(task: i64, remote: &Remote) {
    db::sql("UPDATE tasks SET objectives = json_set(objectives, '$[0].requires_hosted_ci', json('true')) WHERE id = ?1")
        .unwrap()
        .bind(task)
        .statement()
        .await
        .unwrap();
    assessed(task, remote.base).await;
}

/// Whether hosted results of the last carried head are `pending` or `verified`; `None` when no objective needs them.
pub(super) async fn hosted(task: i64) -> Option<String> {
    db::sql(
        "SELECT hosted_ci FROM task_approval_carries WHERE task_id = ?1 ORDER BY id DESC LIMIT 1",
    )
    .unwrap()
    .bind(task)
    .scalar::<Option<String>>()
    .await
    .unwrap()
    .flatten()
}

/// The implementer repaired red CI on the approved head with `head`, which passed its check and is published as a draft.
/// Its reviewer has not been asked.
pub(super) async fn delivered(github: &MockGitHub, remote: &Remote, task: i64, head: &'static str) {
    github.lock().unwrap().pulls.get_mut(&61).unwrap()["draft"] = json!(true);
    publication(task, 61, head).await;
    let source = format!("checks:{}", remote.approved);
    let state = json!({
        "feedback_base": remote.approved, "feedback_source": source,
        "step": {"Agent": {"id": task, "candidate": head, "nudged": false, "turn": {"Pending":
            {"request_id": uuid::Uuid::now_v7(), "prompt": "Review", "event_id": null}}}},
        "review": {"draft":
            {"head": head, "needs_evidence": false, "reviewed": false, "ci": null}}
    });
    for (statement, value) in [
        (
            "INSERT INTO task_feedback_fixups (task_id, source, brief) VALUES (?1, ?2, 'lint (failure)')",
            source,
        ),
        (
            "UPDATE tasks SET status = ?2 WHERE id = ?1",
            "reviewing".to_owned(),
        ),
        (
            "UPDATE task_workflows SET state = ?2 WHERE task_id = ?1",
            state.to_string(),
        ),
    ] {
        db::sql(statement)
            .unwrap()
            .bind(task)
            .bind(value)
            .statement()
            .await
            .unwrap();
    }
}
