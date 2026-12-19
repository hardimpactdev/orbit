//! `task_pull_state`: what the merge queue remembers about one pull request between reads, always for one head. A
//! new head clears what was recorded for an earlier one.

use chrono::{SecondsFormat, Utc};
use laravel::db::default_connection;
use orbit_extension::{HostResult, Refusal, task_merge::FailedCheck};
use orbit_proto::instance_check::Commit;

/// GitHub's dequeue reason for a pull request someone took out of the queue by hand.
const MANUAL: &str = "MANUAL";
/// The failure recorded when GitHub evicts a pull request for red CI without naming the check.
pub(super) const MERGE_QUEUE_CHECK: &str = "merge_queue";

/// The recorded facts of one pull request.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct PullState {
    /// The head whose first red check vetoes queue admission.
    pub failed_sha: Option<String>,
    /// That check's name.
    pub failed_check: Option<String>,
    /// The head GitHub last took out of its merge queue.
    pub dequeued_sha: Option<String>,
    /// GitHub's reason for that dequeue.
    pub dequeued_reason: Option<String>,
    /// The merge group GitHub last destroyed with the pull request in it.
    pub dequeued_group_sha: Option<String>,
}

impl PullState {
    /// The merge group GitHub destroyed when it evicted `head` for red CI, which then failed there rather than on the
    /// head itself.
    pub(super) fn evicted_group(&self, head: &Commit) -> Option<&str> {
        (self.dequeued_sha.as_deref() == Some(head.as_str())
            && matches!(
                self.dequeued_reason.as_deref(),
                Some("CI_FAILURE" | "CI_TIMEOUT")
            ))
        .then_some(self.dequeued_group_sha.as_deref())
        .flatten()
    }

    /// Why `head` must not join the queue: its first red check, which a rerun never clears, or a manual dequeue of the
    /// same head. A new commit clears both.
    pub(super) fn hold(&self, head: &Commit) -> Option<Refusal> {
        if self.failed_sha.as_deref() == Some(head.as_str()) {
            return Some(Refusal::conflict(
                "tasks.pr_merge.failed_check",
                format!(
                    "Check {} failed on head {}. A rerun does not clear it: push a new commit.",
                    self.failed_check.as_deref().unwrap_or("unknown"),
                    head.as_str()
                ),
            ));
        }
        if self.dequeued_sha.as_deref() == Some(head.as_str())
            && self.dequeued_reason.as_deref() == Some(MANUAL)
        {
            return Some(Refusal::conflict(
                "tasks.pr_merge.manually_dequeued",
                format!(
                    "Head {} was taken out of the merge queue by hand. Push a new commit or queue it yourself.",
                    head.as_str()
                ),
            ));
        }
        None
    }
}

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Micros, true)
}

fn database_error(_: laravel::Error) -> Refusal {
    Refusal::new(
        500,
        "internal",
        "Could not access the task pull request state.",
    )
}

fn number(pull: u64) -> HostResult<i64> {
    i64::try_from(pull).map_err(|_| database_error(laravel::Error::msg("pull request number")))
}

async fn execute(query: laravel::db::Query<'_>) -> HostResult<()> {
    query.statement().await.map_err(database_error)?;
    Ok(())
}

/// The facts recorded for pull request `pull`, none when nothing was recorded.
pub(super) async fn read(project: i64, pull: u64) -> HostResult<PullState> {
    let row = default_connection()
        .map_err(database_error)?
        .query(
            "SELECT failed_sha, failed_check, dequeued_sha, dequeued_reason, dequeued_group_sha
             FROM task_pull_state WHERE project_id = ?1 AND pull_request = ?2",
        )
        .bind(project)
        .bind(number(pull)?)
        .select_one()
        .await
        .map_err(database_error)?;
    let Some(row) = row else {
        return Ok(PullState::default());
    };
    let column = |index| row.try_get::<Option<String>>(index).map_err(database_error);
    Ok(PullState {
        failed_sha: column(0)?,
        failed_check: column(1)?,
        dequeued_sha: column(2)?,
        dequeued_reason: column(3)?,
        dequeued_group_sha: column(4)?,
    })
}

/// Clears what was recorded for any head other than the live `head` of the open pull request, then reads what is left.
pub(super) async fn observe(project: i64, pull: u64, head: &Commit) -> HostResult<PullState> {
    let db = default_connection().map_err(database_error)?;
    execute(
        db.query("UPDATE task_pull_state SET open = 1 WHERE project_id = ?1 AND pull_request = ?2")
            .bind(project)
            .bind(number(pull)?),
    )
    .await?;
    execute(
        db.query(
            "UPDATE task_pull_state SET failed_sha = NULL, failed_check = NULL, failed_check_id = NULL,
                failed_run_id = NULL, failed_at = NULL
             WHERE project_id = ?1 AND pull_request = ?2 AND failed_sha IS NOT ?3",
        )
        .bind(project)
        .bind(number(pull)?)
        .bind(head.as_str()),
    )
    .await?;
    execute(
        db.query(
            "UPDATE task_pull_state SET dequeued_sha = NULL, dequeued_reason = NULL, dequeued_group_sha = NULL,
                dequeued_at = NULL
             WHERE project_id = ?1 AND pull_request = ?2 AND dequeued_sha IS NOT ?3",
        )
        .bind(project)
        .bind(number(pull)?)
        .bind(head.as_str()),
    )
    .await?;
    read(project, pull).await
}

/// Records that pull request `pull` is closed, merged or not. What was recorded for its head stays: a red check still
/// vetoes the head if the pull request reopens on it.
pub(super) async fn closed(project: i64, pull: u64) -> HostResult<()> {
    execute(
        default_connection()
            .map_err(database_error)?
            .query(
                "UPDATE task_pull_state SET open = 0 WHERE project_id = ?1 AND pull_request = ?2",
            )
            .bind(project)
            .bind(number(pull)?),
    )
    .await
}

/// Records `check` as the red check on `head`. The first failure stays: a later one, or a rerun, changes nothing, and
/// neither does a failure on another head. Only [`observe`] of a new live head clears it.
pub(super) async fn record_failure(
    project: i64,
    pull: u64,
    head: &Commit,
    check: &FailedCheck,
) -> HostResult<()> {
    execute(
        default_connection()
            .map_err(database_error)?
            .query(
                "INSERT INTO task_pull_state
                    (project_id, pull_request, failed_sha, failed_check, failed_check_id, failed_run_id, failed_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT (project_id, pull_request) DO UPDATE SET
                    failed_sha = excluded.failed_sha, failed_check = excluded.failed_check,
                    failed_check_id = excluded.failed_check_id, failed_run_id = excluded.failed_run_id,
                    failed_at = excluded.failed_at
                 WHERE task_pull_state.failed_sha IS NULL",
            )
            .bind(project)
            .bind(number(pull)?)
            .bind(head.as_str())
            .bind(check.name.as_str())
            .bind(check.id.and_then(|id| i64::try_from(id).ok()))
            .bind(check.run.and_then(|id| i64::try_from(id).ok()))
            .bind(now()),
    )
    .await
}

/// The first conclusive CI result on a task's pull request head.
#[derive(Debug, Clone, Copy)]
pub(super) enum FirstCi<'a> {
    /// Every check on the head settled green.
    Passed,
    /// A check on the head finished red.
    Failed(&'a FailedCheck),
}

/// Keeps task `task`'s first conclusive CI result on pull request `pull` at `head` (`task_first_ci`). Only the first
/// is ever kept: a later push, rerun or result changes nothing, so the task's first pass stays known after its fix-ups
/// and after recorded CI jobs expire.
pub(super) async fn record_first_ci(
    task: i64,
    project: i64,
    pull: u64,
    head: &Commit,
    result: FirstCi<'_>,
) -> HostResult<()> {
    let (outcome, check) = match result {
        FirstCi::Passed => ("passed", None),
        FirstCi::Failed(check) => ("failed", Some(check.name.as_str())),
    };
    execute(
        default_connection()
            .map_err(database_error)?
            .query(
                "INSERT OR IGNORE INTO task_first_ci
                    (task_id, project_id, pull_request, head_sha, outcome, first_check, recorded_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )
            .bind(task)
            .bind(project)
            .bind(number(pull)?)
            .bind(head.as_str())
            .bind(outcome)
            .bind(check)
            .bind(now()),
    )
    .await
}

/// Records GitHub's dequeue of `head` with its reason. An eviction for red CI also vetoes the head, as a red check
/// would.
pub(super) async fn record_dequeue(
    project: i64,
    pull: u64,
    head: &Commit,
    reason: Option<&str>,
) -> HostResult<()> {
    execute(
        default_connection()
            .map_err(database_error)?
            .query(
                "INSERT INTO task_pull_state (project_id, pull_request, dequeued_sha, dequeued_reason, dequeued_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT (project_id, pull_request) DO UPDATE SET
                    dequeued_sha = excluded.dequeued_sha, dequeued_reason = excluded.dequeued_reason,
                    dequeued_group_sha = CASE WHEN task_pull_state.dequeued_sha IS excluded.dequeued_sha
                        THEN task_pull_state.dequeued_group_sha END,
                    dequeued_at = excluded.dequeued_at",
            )
            .bind(project)
            .bind(number(pull)?)
            .bind(head.as_str())
            .bind(reason)
            .bind(now()),
    )
    .await?;
    if matches!(reason, Some("CI_FAILURE" | "CI_TIMEOUT")) {
        let check = FailedCheck {
            name: MERGE_QUEUE_CHECK.to_owned(),
            id: None,
            run: None,
        };
        record_failure(project, pull, head, &check).await?;
    }
    Ok(())
}

/// Records the merge group GitHub destroyed with the pull request at `head` in it. Its reason is kept only when no
/// dequeue of the same head named a more specific one; a group destroyed because it merged records nothing.
pub(super) async fn record_group(
    project: i64,
    pull: u64,
    head: &Commit,
    group: Option<&Commit>,
    reason: Option<&str>,
) -> HostResult<()> {
    if reason == Some("merged") {
        return Ok(());
    }
    execute(
        default_connection()
            .map_err(database_error)?
            .query(
                "INSERT INTO task_pull_state
                    (project_id, pull_request, dequeued_sha, dequeued_reason, dequeued_group_sha, dequeued_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT (project_id, pull_request) DO UPDATE SET
                    dequeued_group_sha = excluded.dequeued_group_sha,
                    dequeued_reason = CASE
                        WHEN task_pull_state.dequeued_sha IS excluded.dequeued_sha
                            AND task_pull_state.dequeued_reason IS NOT NULL
                        THEN task_pull_state.dequeued_reason ELSE excluded.dequeued_reason END,
                    dequeued_at = CASE
                        WHEN task_pull_state.dequeued_sha IS excluded.dequeued_sha
                            AND task_pull_state.dequeued_at IS NOT NULL
                        THEN task_pull_state.dequeued_at ELSE excluded.dequeued_at END,
                    dequeued_sha = excluded.dequeued_sha",
            )
            .bind(project)
            .bind(number(pull)?)
            .bind(head.as_str())
            .bind(reason)
            .bind(group.map(Commit::as_str))
            .bind(now()),
    )
    .await
}

/// Ends a manual dequeue's hold: the pull request was reopened, a fresh request to queue it. A failure veto stays.
pub(super) async fn release_dequeue(project: i64, pull: u64) -> HostResult<()> {
    execute(
        default_connection()
            .map_err(database_error)?
            .query(
                "UPDATE task_pull_state SET dequeued_sha = NULL, dequeued_reason = NULL, dequeued_group_sha = NULL,
                    dequeued_at = NULL
                 WHERE project_id = ?1 AND pull_request = ?2",
            )
            .bind(project)
            .bind(number(pull)?),
    )
    .await
}

/// Forgets a pull request that merged. One closed unmerged keeps its row, so reopening the same head keeps its veto.
pub(super) async fn remove(project: i64, pull: u64) -> HostResult<()> {
    execute(
        default_connection()
            .map_err(database_error)?
            .query("DELETE FROM task_pull_state WHERE project_id = ?1 AND pull_request = ?2")
            .bind(project)
            .bind(number(pull)?),
    )
    .await
}

#[cfg(test)]
mod tests {
    use laravel::Application;

    use super::*;

    fn commit(byte: char) -> Commit {
        Commit::parse(&byte.to_string().repeat(40)).unwrap()
    }

    fn check(name: &str) -> FailedCheck {
        FailedCheck {
            name: name.into(),
            id: Some(7),
            run: Some(9),
        }
    }

    async fn project() -> i64 {
        default_connection()
            .unwrap()
            .query(
                "INSERT INTO projects (id, name, slug, code, source_access)
                 VALUES (1, 'p', 'p', 'PPP', 'github_app')",
            )
            .statement()
            .await
            .unwrap();
        1
    }

    #[laravel::test(app = crate::tests::app)]
    async fn the_first_failure_on_a_head_vetoes_it_until_a_new_head(_app: Application) {
        let project = project().await;
        let (x, y) = (commit('a'), commit('b'));
        record_failure(project, 5, &x, &check("lint"))
            .await
            .unwrap();
        record_failure(project, 5, &x, &check("test"))
            .await
            .unwrap();
        // A late failure of another head never replaces the live head's.
        record_failure(project, 5, &y, &check("old")).await.unwrap();
        let state = observe(project, 5, &x).await.unwrap();
        assert_eq!(state.failed_check.as_deref(), Some("lint"));
        assert_eq!(state.hold(&x).unwrap().code, "tasks.pr_merge.failed_check");

        // A new head clears the veto.
        let state = observe(project, 5, &y).await.unwrap();
        assert_eq!(state, PullState::default());
        assert!(state.hold(&y).is_none());
    }

    #[laravel::test(app = crate::tests::app)]
    async fn dequeues_hold_a_manual_head_and_veto_a_red_eviction(_app: Application) {
        let project = project().await;
        let (x, y, group) = (commit('a'), commit('b'), commit('c'));
        record_dequeue(project, 5, &x, Some("MANUAL"))
            .await
            .unwrap();
        // The group's own reason never replaces the pull request's more specific one for the same head.
        record_group(project, 5, &x, Some(&group), Some("dequeued"))
            .await
            .unwrap();
        let state = read(project, 5).await.unwrap();
        assert_eq!(state.dequeued_reason.as_deref(), Some("MANUAL"));
        assert_eq!(state.dequeued_group_sha.as_deref(), Some(group.as_str()));
        assert_eq!(
            state.hold(&x).unwrap().code,
            "tasks.pr_merge.manually_dequeued"
        );

        record_dequeue(project, 5, &y, Some("CI_FAILURE"))
            .await
            .unwrap();
        let state = observe(project, 5, &y).await.unwrap();
        assert_eq!(state.failed_check.as_deref(), Some("merge_queue"));
        assert_eq!(state.dequeued_group_sha, None);
        assert_eq!(state.hold(&y).unwrap().code, "tasks.pr_merge.failed_check");

        // A group that merged records nothing.
        remove(project, 5).await.unwrap();
        record_group(project, 5, &y, Some(&group), Some("merged"))
            .await
            .unwrap();
        assert_eq!(read(project, 5).await.unwrap(), PullState::default());
    }
}
