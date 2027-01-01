//! `task_pull_state`: what the merge queue remembers about one pull request between reads, always for one head. A
//! new head clears what was recorded for an earlier one.

use chrono::{DateTime, SecondsFormat, Utc};
use laravel::db::default_connection;
use orbit_extension::{HostResult, Refusal, task_merge::FailedCheck};
use orbit_proto::instance_check::Commit;

/// GitHub's dequeue reason for a pull request someone took out of the queue by hand.
pub(super) const MANUAL: &str = "MANUAL";
/// A refused squash merge uses the same head-scoped hold as a manual dequeue.
pub(super) const DIRECT_MERGE_REFUSED: &str = "DIRECT_MERGE_REFUSED";
/// A permanently refused merge-queue enqueue holds that head until a new commit, reopening or live queue re-entry.
pub(super) const ENQUEUE_REFUSED: &str = "ENQUEUE_REFUSED";

/// The reason a destroyed merge group gives when it took the pull request out of the queue, until the pull request's
/// own dequeue names a more specific one.
const GROUP_DEQUEUED: &str = "dequeued";
const DEQUEUE_PENDING: &str = "tasks.pr_merge.dequeue_pending";
/// The failure recorded when GitHub evicts a pull request for red CI without naming the check.
pub(super) const MERGE_QUEUE_CHECK: &str = "merge_queue";

pub(super) fn direct_merge_refused(head: &Commit, details: Option<serde_json::Value>) -> Refusal {
    let refusal = Refusal::conflict(
        "tasks.pr_merge.direct_merge_refused",
        format!(
            "GitHub refused to merge head {}. Push a new commit, reopen the pull request or merge it manually.",
            head.as_str()
        ),
    );
    match details {
        Some(details) => refusal.with_details(details),
        None => refusal,
    }
}

pub(super) fn enqueue_refused(head: &Commit, details: Option<serde_json::Value>) -> Refusal {
    let refusal = Refusal::conflict(
        "tasks.pr_merge.enqueue_refused",
        format!(
            "GitHub refused to enqueue head {}. Fix the repository or app permission, then push a new commit, reopen the pull request or merge it manually.",
            head.as_str()
        ),
    );
    match details {
        Some(details) => refusal.with_details(details),
        None => refusal,
    }
}

/// The wait of a head that left the merge queue for a reason GitHub has not given.
pub(super) fn dequeue_pending(head: &Commit) -> Refusal {
    Refusal::conflict(
        DEQUEUE_PENDING,
        format!(
            "Head {} left the merge queue and GitHub has not yet said why. Its pull request dequeue event decides; a new \
             commit or reopening the pull request also ends the wait.",
            head.as_str()
        ),
    )
}

/// Whether a dequeue for `reason` holds its head.
pub(super) fn holds(reason: &str) -> bool {
    matches!(reason, MANUAL | "CI_FAILURE" | "CI_TIMEOUT")
}

/// The recorded admission hold of one pull request. Its head's first red check is recorded too, as audit evidence only:
/// admission reads live checks, so a rerun that turns them green admits the head.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct PullState {
    /// The head last dequeued or refused a direct merge.
    pub sha: Option<String>,
    /// The dequeue or direct merge refusal reason.
    pub reason: Option<String>,
    /// The merge group GitHub last destroyed with the pull request in it.
    pub group_sha: Option<String>,
    /// Monotonically advances whenever a queue hold is released or replaced by a new head, so
    /// asynchronous eviction work from an earlier queue cycle never acts on a later one.
    pub queue_cycle: i64,
}

impl PullState {
    /// Whether GitHub took `head` out of its merge queue for `CI_FAILURE` or `CI_TIMEOUT`.
    pub(super) fn evicted_for_ci(&self, head: &Commit) -> bool {
        self.sha.as_deref() == Some(head.as_str())
            && matches!(self.reason.as_deref(), Some("CI_FAILURE" | "CI_TIMEOUT"))
    }

    /// The merge group GitHub destroyed when it evicted `head` for red CI, which then failed there rather than on the
    /// head itself.
    pub(super) fn evicted_group(&self, head: &Commit) -> Option<&str> {
        self.evicted_for_ci(head)
            .then_some(self.group_sha.as_deref())
            .flatten()
    }

    /// Whether GitHub permanently refused to merge or enqueue `head`.
    pub(super) fn holds_merge_refusal(&self, head: &Commit) -> bool {
        self.sha.as_deref() == Some(head.as_str())
            && matches!(
                self.reason.as_deref(),
                Some(DIRECT_MERGE_REFUSED | ENQUEUE_REFUSED)
            )
    }

    /// A dequeue or a refused direct merge or enqueue holds only that head. Live CI decides ordinary check failures.
    pub(super) fn hold(&self, head: &Commit) -> Option<Refusal> {
        if self.sha.as_deref() != Some(head.as_str()) {
            return None;
        }
        if self.reason.as_deref() == Some(DIRECT_MERGE_REFUSED) {
            return Some(direct_merge_refused(head, None));
        }
        if self.reason.as_deref() == Some(ENQUEUE_REFUSED) {
            return Some(enqueue_refused(head, None));
        }
        if self.evicted_for_ci(head) {
            return Some(Refusal::conflict(
                "tasks.pr_merge.failed_check",
                format!(
                    "GitHub removed head {} from the merge queue ({}). Queuing it again would repeat that: push a new \
                     commit or queue it yourself.",
                    head.as_str(),
                    self.reason.as_deref().unwrap_or("CI_FAILURE"),
                ),
            ));
        }
        if self.reason.as_deref() == Some(MANUAL) {
            return Some(Refusal::conflict(
                "tasks.pr_merge.manually_dequeued",
                format!(
                    "Head {} was taken out of the merge queue by hand. Push a new commit or queue it yourself.",
                    head.as_str()
                ),
            ));
        }
        if self.reason.as_deref() == Some(GROUP_DEQUEUED) {
            return Some(dequeue_pending(head));
        }
        None
    }

    /// [`Self::hold`] without the wait for a dequeue's reason: for Orbit's own repository GitHub's queue events give it
    /// ([`super::eviction::read`]).
    pub(super) fn settled_hold(&self, head: &Commit) -> Option<Refusal> {
        self.hold(head).filter(|hold| hold.code != DEQUEUE_PENDING)
    }

    /// The reason recorded for `head`, whichever delivery or refusal gave it.
    pub(super) fn reason_for(&self, head: &Commit) -> Option<&str> {
        self.reason
            .as_deref()
            .filter(|_| self.sha.as_deref() == Some(head.as_str()))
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

/// Maximum retired merge group commits remembered per pull request until it merges.
const MAX_RETIRED_GROUPS: usize = 64;

fn parse_retired_groups(raw: Option<&str>) -> Vec<String> {
    raw.and_then(|text| serde_json::from_str::<Vec<String>>(text).ok())
        .unwrap_or_default()
}

fn push_retired_group(retired: &mut Vec<String>, group: Option<&str>) {
    let Some(group) = group else {
        return;
    };
    if retired.iter().any(|existing| existing == group) {
        return;
    }
    retired.push(group.to_owned());
    if retired.len() > MAX_RETIRED_GROUPS {
        let drop_count = retired.len() - MAX_RETIRED_GROUPS;
        retired.drain(..drop_count);
    }
}

fn ts(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Micros, true)
}

fn parse_ts(raw: Option<&str>) -> Option<DateTime<Utc>> {
    raw.and_then(|text| DateTime::parse_from_rfc3339(text).ok())
        .map(|at| at.with_timezone(&Utc))
}

fn max_ts(left: Option<DateTime<Utc>>, right: Option<DateTime<Utc>>) -> Option<DateTime<Utc>> {
    match (left, right) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    }
}

#[derive(Debug, Default)]
struct GroupTracking {
    dequeued_sha: Option<String>,
    dequeued_group_sha: Option<String>,
    dequeued_group_at: Option<DateTime<Utc>>,
    active_group_sha: Option<String>,
    active_group_at: Option<DateTime<Utc>>,
    prior_group_at: Option<DateTime<Utc>>,
    retired: Vec<String>,
}

async fn read_group_tracking(project: i64, pull: u64) -> HostResult<Option<GroupTracking>> {
    let row = default_connection()
        .map_err(database_error)?
        .query(
            "SELECT dequeued_sha, dequeued_group_sha, dequeued_group_at,
                    active_group_sha, active_group_at, prior_group_at, retired_groups
             FROM task_pull_state WHERE project_id = ?1 AND pull_request = ?2",
        )
        .bind(project)
        .bind(number(pull)?)
        .select_one()
        .await
        .map_err(database_error)?;
    let Some(row) = row else {
        return Ok(None);
    };
    let dequeued_sha: Option<String> = row.try_get(0).map_err(database_error)?;
    let dequeued_group_sha: Option<String> = row.try_get(1).map_err(database_error)?;
    let dequeued_group_at: Option<String> = row.try_get(2).map_err(database_error)?;
    let active_group_sha: Option<String> = row.try_get(3).map_err(database_error)?;
    let active_group_at: Option<String> = row.try_get(4).map_err(database_error)?;
    let prior_group_at: Option<String> = row.try_get(5).map_err(database_error)?;
    let retired: Option<String> = row.try_get(6).map_err(database_error)?;
    Ok(Some(GroupTracking {
        dequeued_sha,
        dequeued_group_sha,
        dequeued_group_at: parse_ts(dequeued_group_at.as_deref()),
        active_group_sha,
        active_group_at: parse_ts(active_group_at.as_deref()),
        prior_group_at: parse_ts(prior_group_at.as_deref()),
        retired: parse_retired_groups(retired.as_deref()),
    }))
}

/// The facts recorded for pull request `pull`, none when nothing was recorded.
pub(super) async fn read(project: i64, pull: u64) -> HostResult<PullState> {
    let row = default_connection()
        .map_err(database_error)?
        .query(
            "SELECT dequeued_sha, dequeued_reason, dequeued_group_sha, queue_cycle FROM task_pull_state WHERE project_id = ?1 AND pull_request = ?2",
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
    let queue_cycle: i64 = row.try_get(3).map_err(database_error)?;
    Ok(PullState {
        sha: column(0)?,
        reason: column(1)?,
        group_sha: column(2)?,
        queue_cycle,
    })
}

/// Open pull requests in `project` whose last recorded merge-queue CI eviction matches merge group
/// commit `group`.
pub(super) async fn pulls_for_evicted_group(project: i64, group: &Commit) -> HostResult<Vec<u64>> {
    let rows = default_connection()
        .map_err(database_error)?
        .query(
            "SELECT pull_request FROM task_pull_state
             WHERE project_id = ?1
               AND dequeued_group_sha = ?2
               AND dequeued_reason IN ('CI_FAILURE', 'CI_TIMEOUT')
               AND open = 1
             ORDER BY pull_request",
        )
        .bind(project)
        .bind(group.as_str())
        .select()
        .await
        .map_err(database_error)?;
    let mut pulls = Vec::with_capacity(rows.len());
    for row in rows {
        let pull: i64 = row.try_get(0).map_err(database_error)?;
        if let Ok(pull) = u64::try_from(pull) {
            pulls.push(pull);
        }
    }
    Ok(pulls)
}

/// Clears what was recorded for any head other than the live `head` of the open pull request, then reads what is left.
pub(crate) async fn observe(project: i64, pull: u64, head: &Commit) -> HostResult<PullState> {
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
                failed_run_id = NULL, failed_at = NULL, recovered_at = NULL
             WHERE project_id = ?1 AND pull_request = ?2 AND failed_sha IS NOT ?3",
        )
        .bind(project)
        .bind(number(pull)?)
        .bind(head.as_str()),
    )
    .await?;
    if let Some(mut tracking) = read_group_tracking(project, pull).await?
        && tracking
            .dequeued_sha
            .as_deref()
            .is_some_and(|existing_sha| existing_sha != head.as_str())
    {
        push_retired_group(
            &mut tracking.retired,
            tracking.dequeued_group_sha.as_deref(),
        );
        push_retired_group(&mut tracking.retired, tracking.active_group_sha.as_deref());
        let prior_group_at = max_ts(
            tracking.prior_group_at,
            max_ts(tracking.dequeued_group_at, tracking.active_group_at),
        );
        let retired_json = serde_json::to_string(&tracking.retired)
            .map_err(|_| database_error(laravel::Error::msg("serialize retired_groups")))?;
        execute(
            db.query(
                "UPDATE task_pull_state SET dequeued_sha = NULL, dequeued_reason = NULL, dequeued_group_sha = NULL,
                    dequeued_group_at = NULL, dequeued_at = NULL, active_group_sha = NULL, active_group_at = NULL,
                    prior_group_at = ?4, retired_groups = ?5, queue_cycle = queue_cycle + 1
                 WHERE project_id = ?1 AND pull_request = ?2 AND dequeued_sha IS NOT NULL AND dequeued_sha != ?3",
            )
            .bind(project)
            .bind(number(pull)?)
            .bind(head.as_str())
            .bind(prior_group_at.map(ts))
            .bind(retired_json),
        )
        .await?;
    }
    read(project, pull).await
}

/// Records that a live read found pull request `pull` closed without a merge, also when nothing else was recorded for it.
/// What was recorded for its head stays, and [`observe`] of a reopened one opens it again.
pub(crate) async fn closed(project: i64, pull: u64) -> HostResult<()> {
    execute(
        default_connection()
            .map_err(database_error)?
            .query(
                "INSERT INTO task_pull_state (project_id, pull_request, open) VALUES (?1, ?2, 0)
                 ON CONFLICT (project_id, pull_request) DO UPDATE SET open = 0",
            )
            .bind(project)
            .bind(number(pull)?),
    )
    .await
}

/// Records `check` as the red check on `head`. The first failure stays: a later one only ends the recovery recorded
/// after it, and a failure on another head changes nothing. Only [`observe`] of a new live head clears it.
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
    .await?;
    end_recovery(project, pull, head).await
}

/// Ends the recovery recorded for `head`: a check on it is red again. Its first failure stays as it was recorded, and a
/// head without one records nothing.
pub(super) async fn end_recovery(project: i64, pull: u64, head: &Commit) -> HostResult<()> {
    execute(
        default_connection()
            .map_err(database_error)?
            .query(
                "UPDATE task_pull_state SET recovered_at = NULL
                 WHERE project_id = ?1 AND pull_request = ?2 AND failed_sha = ?3",
            )
            .bind(project)
            .bind(number(pull)?)
            .bind(head.as_str()),
    )
    .await
}

/// Records that a live read found every selected check of `head` green after its recorded failure, which stays. The
/// first such read keeps its time until a newer failure. A head without a recorded failure has nothing to recover.
pub(super) async fn record_recovery(project: i64, pull: u64, head: &Commit) -> HostResult<()> {
    execute(
        default_connection()
            .map_err(database_error)?
            .query(
                "UPDATE task_pull_state SET recovered_at = ?4
                 WHERE project_id = ?1 AND pull_request = ?2 AND failed_sha = ?3 AND recovered_at IS NULL",
            )
            .bind(project)
            .bind(number(pull)?)
            .bind(head.as_str())
            .bind(now()),
    )
    .await
}

/// Whether a failure is recorded on `head`, also once it recovered: a later read can then change its current result.
pub(super) async fn failure_recorded(project: i64, pull: u64, head: &Commit) -> HostResult<bool> {
    let found: Option<i64> = default_connection()
        .map_err(database_error)?
        .query(
            "SELECT 1 FROM task_pull_state
             WHERE project_id = ?1 AND pull_request = ?2 AND failed_sha = ?3",
        )
        .bind(project)
        .bind(number(pull)?)
        .bind(head.as_str())
        .scalar()
        .await
        .map_err(database_error)?;
    Ok(found.is_some())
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

/// Records the live merge group commit observed via `merge_group.checks_requested` while the pull
/// request is queued (unheld). Never creates or alters a dequeue hold, ignores retired or older
/// merge groups, and retires any superseded active merge group so delayed destructions from earlier
/// groups cannot poison a newer eviction cycle.
pub(super) async fn record_active_group(
    project: i64,
    pull: u64,
    group: &Commit,
    group_at: Option<DateTime<Utc>>,
) -> HostResult<()> {
    let mut retired = Vec::new();
    let mut prior_group_at = None;
    let mut effective_group_at = group_at;
    if let Some(tracking) = read_group_tracking(project, pull).await? {
        if tracking.dequeued_sha.is_some() {
            return Ok(());
        }
        if tracking.retired.iter().any(|seen| seen == group.as_str()) {
            return Ok(());
        }
        if let (Some(at), Some(prior)) = (group_at, tracking.prior_group_at)
            && at <= prior
        {
            return Ok(());
        }
        retired = tracking.retired;
        prior_group_at = tracking.prior_group_at;
        if let Some(existing_active) = tracking.active_group_sha.as_deref() {
            if existing_active == group.as_str() {
                effective_group_at = max_ts(group_at, tracking.active_group_at);
            } else {
                if let (Some(at), Some(existing_at)) = (group_at, tracking.active_group_at)
                    && at <= existing_at
                {
                    return Ok(());
                }
                push_retired_group(&mut retired, Some(existing_active));
                prior_group_at = max_ts(prior_group_at, tracking.active_group_at);
            }
        }
    }
    let retired_json = serde_json::to_string(&retired)
        .map_err(|_| database_error(laravel::Error::msg("serialize retired_groups")))?;
    execute(
        default_connection()
            .map_err(database_error)?
            .query(
                "INSERT INTO task_pull_state
                    (project_id, pull_request, active_group_sha, active_group_at, prior_group_at, retired_groups)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT (project_id, pull_request) DO UPDATE SET
                    active_group_sha = excluded.active_group_sha,
                    active_group_at = excluded.active_group_at,
                    prior_group_at = excluded.prior_group_at,
                    retired_groups = excluded.retired_groups",
            )
            .bind(project)
            .bind(number(pull)?)
            .bind(group.as_str())
            .bind(effective_group_at.map(ts))
            .bind(prior_group_at.map(ts))
            .bind(retired_json),
    )
    .await
}

/// Records GitHub's dequeue of `head` with its reason. An eviction for red CI also records the head's first failure,
/// unless one is recorded already, so audits see the evicted head as red.
pub(super) async fn record_dequeue(
    project: i64,
    pull: u64,
    head: &Commit,
    reason: Option<&str>,
) -> HostResult<()> {
    let mut retired = Vec::new();
    let mut prior_group_at = None;
    let mut replacing_head = false;
    if let Some(tracking) = read_group_tracking(project, pull).await? {
        retired = tracking.retired;
        prior_group_at = tracking.prior_group_at;
        if tracking
            .dequeued_sha
            .as_deref()
            .is_some_and(|sha| sha != head.as_str())
        {
            push_retired_group(&mut retired, tracking.dequeued_group_sha.as_deref());
            push_retired_group(&mut retired, tracking.active_group_sha.as_deref());
            prior_group_at = max_ts(
                prior_group_at,
                max_ts(tracking.dequeued_group_at, tracking.active_group_at),
            );
            replacing_head = true;
        }
    }
    let retired_json = serde_json::to_string(&retired)
        .map_err(|_| database_error(laravel::Error::msg("serialize retired_groups")))?;
    execute(
        default_connection()
            .map_err(database_error)?
            .query(
                "INSERT INTO task_pull_state (project_id, pull_request, dequeued_sha, dequeued_reason, dequeued_at, prior_group_at, retired_groups)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT (project_id, pull_request) DO UPDATE SET
                    dequeued_sha = excluded.dequeued_sha, dequeued_reason = excluded.dequeued_reason,
                    dequeued_group_sha = CASE WHEN task_pull_state.dequeued_sha IS excluded.dequeued_sha
                        THEN task_pull_state.dequeued_group_sha END,
                    dequeued_group_at = CASE WHEN task_pull_state.dequeued_sha IS excluded.dequeued_sha
                        THEN task_pull_state.dequeued_group_at END,
                    active_group_sha = CASE WHEN ?8 != 0 THEN NULL ELSE task_pull_state.active_group_sha END,
                    active_group_at = CASE WHEN ?8 != 0 THEN NULL ELSE task_pull_state.active_group_at END,
                    dequeued_at = excluded.dequeued_at,
                    prior_group_at = excluded.prior_group_at,
                    retired_groups = excluded.retired_groups,
                    queue_cycle = CASE WHEN ?8 != 0
                        THEN task_pull_state.queue_cycle + 1 ELSE task_pull_state.queue_cycle END",
            )
            .bind(project)
            .bind(number(pull)?)
            .bind(head.as_str())
            .bind(reason)
            .bind(now())
            .bind(prior_group_at.map(ts))
            .bind(retired_json)
            .bind(i64::from(replacing_head)),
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
///
/// Returns `Ok(true)` when the destruction was accepted for the current eviction cycle, or `Ok(false)` when ignored
/// because the group merged, was already retired, predates the cycle's known merge group, or cannot supersede an
/// already-recorded group. When an unseen older destruction arrived first and a newer timestamped or active-cycle
/// destruction arrives next, the newer group cleanly supersedes and retires the stale one.
pub(super) async fn record_group(
    project: i64,
    pull: u64,
    head: &Commit,
    group: Option<&Commit>,
    group_at: Option<DateTime<Utc>>,
    reason: Option<&str>,
) -> HostResult<bool> {
    if reason == Some("merged") {
        return Ok(false);
    }
    let mut retired = Vec::new();
    let mut prior_group_at = None;
    let mut active_group_sha = None;
    let mut active_group_at = None;
    let mut replacing_head = false;
    if let Some(tracking) = read_group_tracking(project, pull).await? {
        retired = tracking.retired;
        prior_group_at = tracking.prior_group_at;
        active_group_sha = tracking.active_group_sha;
        active_group_at = tracking.active_group_at;
        let same_or_unheld = tracking
            .dequeued_sha
            .as_deref()
            .is_none_or(|sha| sha == head.as_str());
        if let Some(group) = group {
            if retired.iter().any(|seen| seen == group.as_str()) {
                return Ok(false);
            }
            if let (Some(at), Some(prior)) = (group_at, prior_group_at)
                && at <= prior
            {
                return Ok(false);
            }
            let matches_active = same_or_unheld
                && active_group_sha
                    .as_deref()
                    .is_some_and(|active| active == group.as_str());
            if same_or_unheld
                && let Some(active) = active_group_sha.as_deref()
                && active != group.as_str()
            {
                let newer_than_active = match (group_at, active_group_at) {
                    (Some(at), Some(active_at)) => at > active_at,
                    _ => false,
                };
                if newer_than_active {
                    push_retired_group(&mut retired, Some(active));
                    prior_group_at = max_ts(prior_group_at, active_group_at);
                    active_group_sha = None;
                    active_group_at = None;
                } else {
                    return Ok(false);
                }
            }
            if tracking.dequeued_sha.as_deref() == Some(head.as_str())
                && let Some(current) = tracking.dequeued_group_sha.as_deref()
                && current != group.as_str()
            {
                let supersedes = matches_active
                    || match (group_at, tracking.dequeued_group_at) {
                        (Some(at), Some(current_at)) => at > current_at,
                        _ => false,
                    };
                if supersedes {
                    push_retired_group(&mut retired, Some(current));
                    prior_group_at = max_ts(prior_group_at, tracking.dequeued_group_at);
                } else {
                    return Ok(false);
                }
            }
        }
        if tracking
            .dequeued_sha
            .as_deref()
            .is_some_and(|sha| sha != head.as_str())
        {
            push_retired_group(&mut retired, tracking.dequeued_group_sha.as_deref());
            push_retired_group(&mut retired, active_group_sha.as_deref());
            prior_group_at = max_ts(
                prior_group_at,
                max_ts(tracking.dequeued_group_at, active_group_at),
            );
            active_group_sha = None;
            active_group_at = None;
            replacing_head = true;
        }
    }
    let retired_json = serde_json::to_string(&retired)
        .map_err(|_| database_error(laravel::Error::msg("serialize retired_groups")))?;
    execute(
        default_connection()
            .map_err(database_error)?
            .query(
                "INSERT INTO task_pull_state
                    (project_id, pull_request, dequeued_sha, dequeued_reason, dequeued_group_sha, dequeued_group_at,
                     dequeued_at, active_group_sha, active_group_at, prior_group_at, retired_groups)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
                 ON CONFLICT (project_id, pull_request) DO UPDATE SET
                    dequeued_group_sha = CASE
                        WHEN excluded.dequeued_group_sha IS NOT NULL THEN excluded.dequeued_group_sha
                        WHEN task_pull_state.dequeued_sha IS excluded.dequeued_sha THEN task_pull_state.dequeued_group_sha
                        ELSE NULL END,
                    dequeued_group_at = CASE
                        WHEN excluded.dequeued_group_sha IS NOT NULL
                            AND excluded.dequeued_group_sha IS NOT task_pull_state.dequeued_group_sha
                        THEN excluded.dequeued_group_at
                        WHEN excluded.dequeued_group_at IS NOT NULL THEN excluded.dequeued_group_at
                        WHEN task_pull_state.dequeued_sha IS excluded.dequeued_sha THEN task_pull_state.dequeued_group_at
                        ELSE NULL END,
                    dequeued_reason = CASE
                        WHEN task_pull_state.dequeued_sha IS excluded.dequeued_sha
                            AND task_pull_state.dequeued_reason IS NOT NULL
                        THEN task_pull_state.dequeued_reason ELSE excluded.dequeued_reason END,
                    dequeued_at = CASE
                        WHEN task_pull_state.dequeued_sha IS excluded.dequeued_sha
                            AND task_pull_state.dequeued_at IS NOT NULL
                        THEN task_pull_state.dequeued_at ELSE excluded.dequeued_at END,
                    dequeued_sha = excluded.dequeued_sha,
                    active_group_sha = excluded.active_group_sha,
                    active_group_at = excluded.active_group_at,
                    prior_group_at = excluded.prior_group_at,
                    retired_groups = excluded.retired_groups,
                    queue_cycle = CASE WHEN ?12 != 0
                        THEN task_pull_state.queue_cycle + 1 ELSE task_pull_state.queue_cycle END",
            )
            .bind(project)
            .bind(number(pull)?)
            .bind(head.as_str())
            .bind(reason)
            .bind(group.map(Commit::as_str))
            .bind(group_at.map(ts))
            .bind(now())
            .bind(active_group_sha.as_deref())
            .bind(active_group_at.map(ts))
            .bind(prior_group_at.map(ts))
            .bind(retired_json)
            .bind(i64::from(replacing_head)),
    )
    .await?;
    Ok(true)
}

/// Ends a dequeue's hold: the pull request was reopened, a fresh request to queue it, or Orbit queued it again, a new
/// queue cycle whose own dequeue and destroyed group decide. The recorded failure stays.
pub(super) async fn release_dequeue(project: i64, pull: u64) -> HostResult<()> {
    let Some(mut tracking) = read_group_tracking(project, pull).await? else {
        return Ok(());
    };
    push_retired_group(
        &mut tracking.retired,
        tracking.dequeued_group_sha.as_deref(),
    );
    push_retired_group(&mut tracking.retired, tracking.active_group_sha.as_deref());
    let prior_group_at = max_ts(
        tracking.prior_group_at,
        max_ts(tracking.dequeued_group_at, tracking.active_group_at),
    );
    let retired_json = serde_json::to_string(&tracking.retired)
        .map_err(|_| database_error(laravel::Error::msg("serialize retired_groups")))?;
    execute(
        default_connection()
            .map_err(database_error)?
            .query(
                "UPDATE task_pull_state SET dequeued_sha = NULL, dequeued_reason = NULL, dequeued_group_sha = NULL,
                    dequeued_group_at = NULL, dequeued_at = NULL, active_group_sha = NULL, active_group_at = NULL,
                    prior_group_at = ?3, retired_groups = ?4, queue_cycle = queue_cycle + 1
                 WHERE project_id = ?1 AND pull_request = ?2",
            )
            .bind(project)
            .bind(number(pull)?)
            .bind(prior_group_at.map(ts))
            .bind(retired_json),
    )
    .await
}

/// Forgets a pull request that merged. One closed unmerged keeps its row, so its first red check stays recorded.
pub(super) async fn remove(project: i64, pull: u64) -> HostResult<()> {
    execute(
        default_connection()
            .map_err(database_error)?
            .query("DELETE FROM task_pull_state WHERE project_id = ?1 AND pull_request = ?2")
            .bind(project)
            .bind(number(pull)?),
    )
    .await?;
    super::eviction::forget(project, pull).await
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

    /// The recorded first failure: its check and whether it has a time.
    async fn failure(project: i64) -> (Option<String>, Option<String>, bool) {
        let row = default_connection()
            .unwrap()
            .query(
                "SELECT failed_sha, failed_check, failed_at IS NOT NULL FROM task_pull_state
                 WHERE project_id = ?1 AND pull_request = 5",
            )
            .bind(project)
            .select_one()
            .await
            .unwrap()
            .unwrap();
        (
            row.try_get(0).unwrap(),
            row.try_get(1).unwrap(),
            row.try_get::<i64>(2).unwrap() == 1,
        )
    }

    async fn open(project: i64) -> Option<i64> {
        default_connection()
            .unwrap()
            .query("SELECT open FROM task_pull_state WHERE project_id = ?1 AND pull_request = 5")
            .bind(project)
            .scalar()
            .await
            .unwrap()
    }

    /// A close is remembered without an earlier record, holds no head and gives way to a live read that finds the pull
    /// request open. An open one without a record gets none.
    #[laravel::test(app = crate::tests::app)]
    async fn a_close_is_remembered_without_an_earlier_record(_app: Application) {
        let project = project().await;
        let head = commit('a');
        observe(project, 5, &head).await.unwrap();
        assert_eq!(open(project).await, None);
        for _ in 0..2 {
            closed(project, 5).await.unwrap();
            assert_eq!(open(project).await, Some(0));
            assert_eq!(read(project, 5).await.unwrap(), PullState::default());
        }
        let state = observe(project, 5, &head).await.unwrap();
        assert_eq!(
            (open(project).await, state),
            (Some(1), PullState::default())
        );
        // What is recorded later still finds its place, and a close keeps it.
        record_failure(project, 5, &head, &check("lint"))
            .await
            .unwrap();
        closed(project, 5).await.unwrap();
        assert_eq!(open(project).await, Some(0));
        assert_eq!(failure(project).await.1.as_deref(), Some("lint"));
    }

    #[laravel::test(app = crate::tests::app)]
    async fn the_first_failure_on_a_head_is_kept_as_evidence_without_holding_it(_app: Application) {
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
        assert_eq!(
            failure(project).await,
            (Some(x.as_str().to_owned()), Some("lint".to_owned()), true)
        );
        // Admission reads live checks: a rerun that turns them green admits the head.
        assert!(state.hold(&x).is_none());

        // A new head clears the evidence.
        let state = observe(project, 5, &y).await.unwrap();
        assert_eq!(state, PullState::default());
        assert_eq!(failure(project).await, (None, None, false));
        assert!(state.hold(&y).is_none());
    }

    /// A green rerun ends a failure without erasing it. A newer failure ends the recovery, and a new head clears both.
    #[laravel::test(app = crate::tests::app)]
    async fn a_green_rerun_recovers_the_failure_it_keeps(_app: Application) {
        let project = project().await;
        let (x, y) = (commit('a'), commit('b'));
        let recorded = async |head: &Commit| failure_recorded(project, 5, head).await.unwrap();
        let stands = async |head: &Commit| {
            let recovered: Option<i64> = default_connection()
                .unwrap()
                .query("SELECT recovered_at IS NOT NULL FROM task_pull_state WHERE failed_sha = ?1")
                .bind(head.as_str())
                .scalar()
                .await
                .unwrap();
            recovered == Some(0)
        };
        // Green CI without a recorded failure records nothing.
        record_recovery(project, 5, &x).await.unwrap();
        assert_eq!(open(project).await, None);
        assert!(!stands(&x).await);

        let kept = (Some(x.as_str().to_owned()), Some("lint".to_owned()), true);
        record_failure(project, 5, &x, &check("lint"))
            .await
            .unwrap();
        assert!(stands(&x).await);
        // Another head's result says nothing about this one.
        record_recovery(project, 5, &y).await.unwrap();
        assert!(stands(&x).await && !stands(&y).await);
        for _ in 0..2 {
            record_recovery(project, 5, &x).await.unwrap();
            assert!(!stands(&x).await);
            record_failure(project, 5, &y, &check("old")).await.unwrap();
            assert!(!stands(&x).await);
            assert_eq!(failure(project).await, kept);
            record_failure(project, 5, &x, &check("test"))
                .await
                .unwrap();
            assert!(stands(&x).await);
            assert_eq!(failure(project).await, kept);
        }
        // A live read that finds it red again ends the recovery alike, and only for this head.
        record_recovery(project, 5, &x).await.unwrap();
        assert!(recorded(&x).await && !recorded(&y).await);
        end_recovery(project, 5, &y).await.unwrap();
        assert!(!stands(&x).await);
        end_recovery(project, 5, &x).await.unwrap();
        assert!(stands(&x).await);
        assert_eq!(failure(project).await, kept);

        // The recovery of one head never covers a failure of the next.
        record_recovery(project, 5, &x).await.unwrap();
        observe(project, 5, &x).await.unwrap();
        assert!(!stands(&x).await);
        observe(project, 5, &y).await.unwrap();
        assert_eq!(failure(project).await, (None, None, false));
        record_failure(project, 5, &y, &check("test"))
            .await
            .unwrap();
        assert!(stands(&y).await);
    }

    #[laravel::test(app = crate::tests::app)]
    async fn dequeues_hold_a_manual_head_and_a_red_eviction(_app: Application) {
        let project = project().await;
        let (x, y, group) = (commit('a'), commit('b'), commit('c'));
        record_dequeue(project, 5, &x, Some("MANUAL"))
            .await
            .unwrap();
        // The group's own reason never replaces the pull request's more specific one for the same head.
        assert!(
            record_group(project, 5, &x, Some(&group), None, Some("dequeued"))
                .await
                .unwrap()
        );
        let state = read(project, 5).await.unwrap();
        assert_eq!(state.reason.as_deref(), Some("MANUAL"));
        assert_eq!(state.group_sha.as_deref(), Some(group.as_str()));
        assert_eq!(
            state.hold(&x).unwrap().code,
            "tasks.pr_merge.manually_dequeued"
        );

        assert!(!state.evicted_for_ci(&x));

        for reason in ["CI_FAILURE", "CI_TIMEOUT"] {
            remove(project, 5).await.unwrap();
            record_dequeue(project, 5, &y, Some(reason)).await.unwrap();
            let state = observe(project, 5, &y).await.unwrap();
            assert_eq!(failure(project).await.1.as_deref(), Some("merge_queue"));
            assert_eq!(state.group_sha, None);
            assert!(state.evicted_for_ci(&y));
            assert!(!state.evicted_for_ci(&x));
            let hold = state.hold(&y).unwrap();
            assert_eq!(hold.code, "tasks.pr_merge.failed_check");
            assert!(hold.message.contains(reason), "{}", hold.message);
            assert!(!hold.message.contains("rerun"), "{}", hold.message);
        }

        // A destroyed group seen before the dequeue holds the head until the dequeue names its reason, which then
        // decides alone.
        for (reason, held) in [
            ("CI_TIMEOUT", Some("tasks.pr_merge.failed_check")),
            ("MANUAL", Some("tasks.pr_merge.manually_dequeued")),
            ("QUEUE_CLEARED", None),
        ] {
            remove(project, 5).await.unwrap();
            assert!(
                record_group(project, 5, &y, Some(&group), None, Some("dequeued"))
                    .await
                    .unwrap()
            );
            let state = observe(project, 5, &y).await.unwrap();
            assert_eq!(
                state.hold(&y).unwrap().code,
                "tasks.pr_merge.dequeue_pending"
            );
            assert!(state.hold(&x).is_none());
            record_dequeue(project, 5, &y, Some(reason)).await.unwrap();
            let state = read(project, 5).await.unwrap();
            assert_eq!(state.group_sha.as_deref(), Some(group.as_str()));
            assert_eq!(state.hold(&y).map(|hold| hold.code), held);
        }

        record_dequeue(project, 5, &x, Some(DIRECT_MERGE_REFUSED))
            .await
            .unwrap();
        let state = read(project, 5).await.unwrap();
        assert!(state.holds_merge_refusal(&x));
        assert!(!state.holds_merge_refusal(&y));
        assert_eq!(
            state.hold(&x).unwrap().code,
            "tasks.pr_merge.direct_merge_refused"
        );
        assert!(state.hold(&y).is_none());
        assert!(!state.evicted_for_ci(&x));
        release_dequeue(project, 5).await.unwrap();
        assert!(read(project, 5).await.unwrap().hold(&x).is_none());

        record_dequeue(project, 5, &x, Some(ENQUEUE_REFUSED))
            .await
            .unwrap();
        let state = read(project, 5).await.unwrap();
        assert!(state.holds_merge_refusal(&x));
        assert!(!state.holds_merge_refusal(&y));
        assert_eq!(
            state.hold(&x).unwrap().code,
            "tasks.pr_merge.enqueue_refused"
        );
        assert!(state.hold(&y).is_none());
        assert!(!state.evicted_for_ci(&x));
        release_dequeue(project, 5).await.unwrap();
        assert!(read(project, 5).await.unwrap().hold(&x).is_none());

        // A group that merged records nothing.
        remove(project, 5).await.unwrap();
        assert!(
            !record_group(project, 5, &y, Some(&group), None, Some("merged"))
                .await
                .unwrap()
        );
        assert_eq!(read(project, 5).await.unwrap(), PullState::default());
    }

    #[laravel::test(app = crate::tests::app)]
    async fn pulls_for_evicted_group_matches_only_open_ci_evictions(_app: Application) {
        let project = project().await;
        let (head, moved, group) = (commit('a'), commit('b'), commit('c'));
        record_dequeue(project, 5, &head, Some("CI_FAILURE"))
            .await
            .unwrap();
        assert!(
            record_group(project, 5, &head, Some(&group), None, Some("dequeued"))
                .await
                .unwrap()
        );
        record_dequeue(project, 6, &head, Some("CI_TIMEOUT"))
            .await
            .unwrap();
        assert!(
            record_group(project, 6, &head, Some(&group), None, Some("dequeued"))
                .await
                .unwrap()
        );
        // A manual dequeue on the same merge group does not match.
        record_dequeue(project, 7, &head, Some("MANUAL"))
            .await
            .unwrap();
        assert!(
            record_group(project, 7, &head, Some(&group), None, Some("dequeued"))
                .await
                .unwrap()
        );

        assert_eq!(
            pulls_for_evicted_group(project, &group).await.unwrap(),
            vec![5, 6]
        );
        // Closing a pull request excludes it until a live read finds it open again.
        closed(project, 5).await.unwrap();
        assert_eq!(
            pulls_for_evicted_group(project, &group).await.unwrap(),
            vec![6]
        );
        observe(project, 5, &head).await.unwrap();
        assert_eq!(
            pulls_for_evicted_group(project, &group).await.unwrap(),
            vec![5, 6]
        );
        // Releasing the dequeue or moving to a new head clears the match.
        release_dequeue(project, 5).await.unwrap();
        assert_eq!(
            pulls_for_evicted_group(project, &group).await.unwrap(),
            vec![6]
        );
        observe(project, 6, &moved).await.unwrap();
        assert_eq!(
            pulls_for_evicted_group(project, &group).await.unwrap(),
            Vec::<u64>::new()
        );
    }

    #[laravel::test(app = crate::tests::app)]
    async fn queue_cycle_advances_on_release_and_delayed_groups_never_replace_newer_ones(
        _app: Application,
    ) {
        let project = project().await;
        let (head, next, g1, g2) = (commit('a'), commit('b'), commit('c'), commit('d'));

        // Cycle 0: evicted with g1.
        record_dequeue(project, 5, &head, Some("CI_FAILURE"))
            .await
            .unwrap();
        assert!(
            record_group(project, 5, &head, Some(&g1), None, Some("dequeued"))
                .await
                .unwrap()
        );
        let cycle0 = read(project, 5).await.unwrap();
        assert_eq!(cycle0.queue_cycle, 0);
        assert_eq!(cycle0.group_sha.as_deref(), Some(g1.as_str()));

        // Re-entry releases hold, retires g1, and advances queue_cycle.
        release_dequeue(project, 5).await.unwrap();
        let released = read(project, 5).await.unwrap();
        assert_eq!(released.queue_cycle, 1);
        assert!(released.hold(&head).is_none());

        // Observing the same head while unheld does not bump queue_cycle or forget retired groups.
        let observed = observe(project, 5, &head).await.unwrap();
        assert_eq!(observed.queue_cycle, 1);

        // A replayed destruction for retired g1 is ignored completely.
        assert!(
            !record_group(project, 5, &head, Some(&g1), None, Some("dequeued"))
                .await
                .unwrap()
        );
        let after_replay = read(project, 5).await.unwrap();
        assert!(after_replay.hold(&head).is_none());
        assert_eq!(after_replay.group_sha, None);

        // Cycle 1: evicted again on the same head with g2.
        record_dequeue(project, 5, &head, Some("CI_FAILURE"))
            .await
            .unwrap();
        assert!(
            record_group(project, 5, &head, Some(&g2), None, Some("dequeued"))
                .await
                .unwrap()
        );
        let cycle1 = read(project, 5).await.unwrap();
        assert_eq!(cycle1.queue_cycle, 1);
        assert_eq!(cycle1.group_sha.as_deref(), Some(g2.as_str()));

        // Even an unseen delayed group g3 cannot overwrite g2 in the active cycle.
        let g3 = commit('e');
        assert!(
            !record_group(project, 5, &head, Some(&g3), None, Some("dequeued"))
                .await
                .unwrap()
        );
        assert_eq!(
            read(project, 5).await.unwrap().group_sha.as_deref(),
            Some(g2.as_str())
        );

        // Moving to a new head retires g2 and advances queue_cycle.
        let moved = observe(project, 5, &next).await.unwrap();
        assert_eq!(moved.queue_cycle, 2);
        assert!(moved.hold(&next).is_none());
        assert!(
            !record_group(project, 5, &next, Some(&g2), None, Some("dequeued"))
                .await
                .unwrap()
        );
        assert!(read(project, 5).await.unwrap().hold(&next).is_none());
    }

    #[laravel::test(app = crate::tests::app)]
    async fn unseen_earlier_cycle_destruction_cannot_block_newer_cycle_group(_app: Application) {
        let project = project().await;
        let (head, g1, g2) = (commit('a'), commit('c'), commit('d'));
        let t1 = DateTime::parse_from_rfc3339("2026-12-31T18:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let t2 = DateTime::parse_from_rfc3339("2026-12-31T18:05:00Z")
            .unwrap()
            .with_timezone(&Utc);

        // Case 1: cycle 0 saw checks_requested(g1); release retires g1 even without destroyed(g1).
        record_active_group(project, 5, &g1, Some(t1))
            .await
            .unwrap();
        record_dequeue(project, 5, &head, Some("CI_FAILURE"))
            .await
            .unwrap();
        release_dequeue(project, 5).await.unwrap();
        record_dequeue(project, 5, &head, Some("CI_FAILURE"))
            .await
            .unwrap();
        assert!(
            !record_group(project, 5, &head, Some(&g1), Some(t1), Some("dequeued"))
                .await
                .unwrap()
        );
        assert_eq!(read(project, 5).await.unwrap().group_sha, None);
        assert!(
            record_group(project, 5, &head, Some(&g2), Some(t2), Some("dequeued"))
                .await
                .unwrap()
        );
        assert_eq!(
            read(project, 5).await.unwrap().group_sha.as_deref(),
            Some(g2.as_str())
        );

        // Case 2: cycle 0 missed checks_requested(g1), but cycle 1 saw checks_requested(g2) before eviction.
        record_dequeue(project, 6, &head, Some("CI_FAILURE"))
            .await
            .unwrap();
        release_dequeue(project, 6).await.unwrap();
        record_active_group(project, 6, &g2, None).await.unwrap();
        record_dequeue(project, 6, &head, Some("CI_FAILURE"))
            .await
            .unwrap();
        assert!(
            !record_group(project, 6, &head, Some(&g1), None, Some("dequeued"))
                .await
                .unwrap()
        );
        assert_eq!(read(project, 6).await.unwrap().group_sha, None);
        assert!(
            record_group(project, 6, &head, Some(&g2), None, Some("dequeued"))
                .await
                .unwrap()
        );
        assert_eq!(
            read(project, 6).await.unwrap().group_sha.as_deref(),
            Some(g2.as_str())
        );

        // Case 3: both checks_requested missed, delayed g1(t1) arrives before g2(t2).
        // Newer g2(t2) cleanly supersedes and retires g1(t1), and a replay of g1(t1) is rejected.
        record_dequeue(project, 7, &head, Some("CI_FAILURE"))
            .await
            .unwrap();
        release_dequeue(project, 7).await.unwrap();
        record_dequeue(project, 7, &head, Some("CI_FAILURE"))
            .await
            .unwrap();
        assert!(
            record_group(project, 7, &head, Some(&g1), Some(t1), Some("dequeued"))
                .await
                .unwrap()
        );
        assert_eq!(
            read(project, 7).await.unwrap().group_sha.as_deref(),
            Some(g1.as_str())
        );
        assert!(
            record_group(project, 7, &head, Some(&g2), Some(t2), Some("dequeued"))
                .await
                .unwrap()
        );
        assert_eq!(
            read(project, 7).await.unwrap().group_sha.as_deref(),
            Some(g2.as_str())
        );
        assert!(
            !record_group(project, 7, &head, Some(&g1), Some(t1), Some("dequeued"))
                .await
                .unwrap()
        );
        assert_eq!(
            read(project, 7).await.unwrap().group_sha.as_deref(),
            Some(g2.as_str())
        );
    }
}
