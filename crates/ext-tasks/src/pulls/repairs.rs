//! Shared repairs of a red base branch: one repair task per check that is red on the branch a task pull request
//! targets. A task pull request whose every concrete failing check is also red there waits for those repairs instead
//! of spending its own red CI rounds on a failure it did not cause. A repair ends when Tasks finishes its task.
//!
//! A repair that ends without making its check green opens no second repair on the same base commit, and at most
//! [`MAX_CONSECUTIVE_REPAIRS`] open in a row until the check is seen green on the base branch again. A task that waited
//! keeps waiting while the base branch's checks still run, then gets one round to merge the repaired base branch.

use std::fmt::{self, Write as _};

use laravel::db::{Query, default_connection};
use orbit_extension::{
    Host, HostResult, Refusal,
    ci::FailureSignature,
    task_groups::{ReadyTaskGroup, TaskGroups},
};

use super::{
    TASKS,
    attribution::Attribution,
    github_error,
    red_ci::{self, Failing, RedCi},
};
use crate::{
    github::{CheckRun, CommitStatus},
    groups::Groups,
};

/// The refusal recorded on a task whose red CI waits for shared repairs of its base branch.
pub(crate) const MAIN_RED: &str = "tasks.pr_merge.main_red";
const OPEN: &str = "tasks.main_repair";
const FINISH: &str = "tasks.main_repair_finish";
/// The only App whose check runs count for red CI.
const CHECK_APP: &str = "github-actions";
/// Checks that summarize other jobs rather than run one of their own: Orbit CI's planner, verdicts and gates
/// (`.github/workflows/`), each as its job names it. A job of a reusable workflow reports as `<caller> / <job>`.
const AGGREGATES: [&str; 13] = [
    "Required checks",
    "Checks verdict",
    "checks-verdict",
    "Plan",
    "Conn checks",
    "Conn for Mac checks",
    "Conn iOS checks",
    "Conn Server checks",
    "Require protected checks",
    "Main deploy ready",
    "Deployment gate inactive",
    "Linux deploy ready",
    "Linux deployment gate inactive",
];
/// The whole-workflow verdicts of Orbit CI: each finishes only once every job of the run did. A planner or a reusable
/// workflow's own gate finishes while other jobs still run, so it never settles a check that did not run.
const VERDICTS: [&str; 3] = ["Required checks", "Checks verdict", "checks-verdict"];
/// The longest repair task title, the Tasks limit.
const MAX_TITLE_CHARS: usize = 160;
/// Repairs of one check that may end in a row while the check never shows green on the base branch.
const MAX_CONSECUTIVE_REPAIRS: i64 = 2;

/// Whether a check summarizes other jobs, so it is never a failure of its own.
pub(super) fn aggregate(name: &str) -> bool {
    AGGREGATES.contains(&job(name))
}

/// Whether a check is a whole-workflow verdict, which finishes only once every other job of its run did.
fn verdict(name: &str) -> bool {
    VERDICTS.contains(&name)
}

/// A check run's own job name, without the `<caller> / ` GitHub puts before a reusable workflow's jobs.
fn job(name: &str) -> &str {
    name.rsplit(" / ").next().unwrap_or(name)
}

/// The shared repairs a task's red CI waits for.
#[derive(Debug)]
pub(super) struct Hold {
    base_branch: String,
    base_sha: String,
    /// Each failing check with its repair task.
    repairs: Vec<(String, i64)>,
    /// Whether a check's repairs are spent: its last repair ended with the check still red.
    exhausted: bool,
}

impl Hold {
    /// Whether a person must repair the base branch.
    pub(super) fn exhausted(&self) -> bool {
        self.exhausted
    }
}

impl fmt::Display for Hold {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let short = self.base_sha.get(..12).unwrap_or(&self.base_sha);
        write!(
            f,
            "Red on {} at {short} too, so waiting for shared repairs:",
            self.base_branch
        )?;
        for (check, task) in &self.repairs {
            write!(f, " {check} (task {task})")?;
        }
        if self.exhausted {
            write!(
                f,
                ". Automatic repairs are spent for a check still red: repair {} by hand",
                self.base_branch
            )?;
        }
        Ok(())
    }
}

/// What red CI shared with the base branch means for a task pull request.
#[derive(Debug)]
pub(crate) enum Shared {
    /// The task repairs its own red CI.
    Own,
    /// The task waits for shared repairs.
    Held(Hold),
    /// The task waited for shared repairs and the base branch's checks still run: it keeps waiting.
    Settling,
    /// The task waited for shared repairs and the base branch is no longer red on its checks: the instruction that
    /// starts its merge round.
    Released(String),
}

/// A failing check of a task pull request, as the tip of its base branch shows it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Base {
    Red,
    Green,
    /// Still running, or not run while a repair is active or before the base branch's checks settled.
    Pending,
    /// Neither red nor green once the base branch's checks settled: skipped, neutral or never run.
    Settled,
}

/// How `name` stands on the base branch's `runs` and `statuses`; `active` is its active repair task.
fn base(name: &str, runs: &[CheckRun], statuses: &[CommitStatus], active: Option<i64>) -> Base {
    let runs_of = || actions(runs).filter(|run| run.name == name);
    let statuses_of = || statuses.iter().filter(|status| status.context == name);
    if runs_of().any(CheckRun::failed)
        || statuses_of().any(|status| matches!(status.state.as_str(), "failure" | "error"))
    {
        return Base::Red;
    }
    if runs_of()
        .any(|run| run.status == "completed" && run.conclusion.as_deref() == Some("success"))
        || statuses_of().any(|status| status.state == "success")
    {
        return Base::Green;
    }
    if runs_of().any(|run| run.status != "completed")
        || statuses_of().next().is_some()
        || active.is_some()
    {
        return Base::Pending;
    }
    // Only skipped or neutral: settled, but not green, so it never resets the cap on repairs.
    if runs_of().next().is_some() {
        return Base::Settled;
    }
    // Never run on this commit: settled once a whole-workflow verdict or every job finished.
    let settled = actions(runs).any(|run| verdict(&run.name) && run.status == "completed")
        || (actions(runs).next().is_some() && actions(runs).all(|run| run.status == "completed"));
    if settled {
        Base::Settled
    } else {
        Base::Pending
    }
}

/// The shared repairs `red` waits for: when it has at least one concrete failing check and each is red on the tip
/// of its base branch too, one active repair task per check, created where none is active yet and the check's repairs
/// are not spent. [`Shared::Own`] when the task repairs its own red CI, as every shared repair task does. A task that
/// waited, its recorded `refusal` being [`MAIN_RED`], keeps waiting while the base branch's checks still run, then is
/// released.
///
/// `attribution` holds the failures of the published head. A check counts as red on the base branch only when the job
/// that fails it on the tip now fails the same way: another failure of the same job, or one of an earlier attempt or
/// push, is not this task's to wait for. A merge group's checks have none.
pub(super) async fn hold(
    host: &dyn Host,
    red: &RedCi<'_>,
    failing: &[Failing<'_>],
    attribution: Option<&Attribution>,
    refusal: Option<&str>,
) -> HostResult<Shared> {
    let project = red.repository.project;
    let mut checks: Vec<&str> = failing
        .iter()
        .filter(|check| check.concrete())
        .map(|check| check.name)
        .collect();
    checks.sort_unstable();
    checks.dedup();
    if checks.is_empty() || repairing(red.task).await?.is_some() {
        return Ok(Shared::Own);
    }
    let github = &red.repository.github;
    let base_sha = github
        .branch_head(red.base_branch)
        .await
        .map_err(github_error)?;
    let (runs, statuses) = futures::try_join!(
        github.check_runs(&base_sha),
        github.commit_statuses(&base_sha),
    )
    .map_err(github_error)?;
    let mut states = Vec::with_capacity(checks.len());
    let mut base_states = Vec::with_capacity(checks.len());
    for &check in &checks {
        let state = base(
            check,
            &runs,
            &statuses,
            active(project, red.base_branch, check).await?,
        );
        if state == Base::Green {
            resolve(project, red.base_branch, check, &base_sha).await?;
        }
        let failed = actions(&runs)
            .filter(|run| run.name == check && run.failed())
            .filter_map(CheckRun::job)
            .collect();
        let same = attribution.is_none_or(|found| found.fails_in(check, &failed));
        base_states.push(state);
        states.push(if state != Base::Red || same {
            state
        } else if refusal == Some(MAIN_RED)
            && attribution.is_some_and(|found| found.uncompared(check, &failed))
        {
            // Whether the failure it waits for is gone is not known yet.
            Base::Pending
        } else {
            Base::Settled
        });
    }
    if !states.iter().all(|state| *state == Base::Red) {
        if refusal != Some(MAIN_RED) {
            return Ok(Shared::Own);
        }
        let awaited = crate::store::awaited_base(red.task)
            .await?
            .filter(|held| held.branch == red.base_branch);
        let is_held = |check: &str| {
            awaited
                .as_ref()
                .is_some_and(|held| held.checks.iter().any(|name| name == check))
        };
        if checks
            .iter()
            .zip(&states)
            .any(|(check, state)| is_held(check) && *state == Base::Pending)
        {
            return Ok(Shared::Settling);
        }
        let repaired: Vec<&str> = checks
            .iter()
            .zip(&base_states)
            .filter(|(check, state)| is_held(check) && matches!(state, Base::Green | Base::Settled))
            .map(|(check, _)| *check)
            .collect();
        return Ok(if repaired.is_empty() {
            // No held check on this base branch genuinely recovered (either all held checks are still
            // red with the same or a different failure, or the held branch/head changed): end the hold
            // without asking to merge an unrecovered base branch.
            Shared::Own
        } else {
            Shared::Released(release(red.base_branch, &base_sha, &repaired))
        });
    }

    // Read job logs before the transaction, only for repairs that can open.
    let mut drafts = Vec::new();
    for &check in &checks {
        if active(project, red.base_branch, check).await?.is_none()
            && spent(project, red.base_branch, &base_sha, check)
                .await?
                .is_none()
        {
            let job = actions(&runs).find(|run| run.name == check && run.failed());
            let log = match (red.repository_id, job.and_then(CheckRun::job)) {
                (Some(repository), Some(job)) => {
                    Some(red_ci::job_log(host, project, repository, job).await)
                }
                _ => None,
            };
            let details = job.and_then(|run| run.details_url.as_deref());
            drafts.push((
                check,
                draft(red.base_branch, &base_sha, check, details, log.as_deref()),
            ));
        }
    }
    let groups = Groups;
    let mut repairs = Vec::with_capacity(checks.len());
    let mut exhausted = false;
    // One transaction on the Hub's one connection: concurrent pull requests never open a second repair.
    host.commit_project_operation(
        OPEN,
        project,
        Box::pin(async {
            let mut opened = false;
            for &check in &checks {
                let task = if let Some(task) = active(project, red.base_branch, check).await? {
                    task
                } else if let Some(task) = spent(project, red.base_branch, &base_sha, check).await?
                {
                    // The task stays held, so pull requests the failure does not concern spend no rounds on it.
                    tracing::warn!(
                        project,
                        branch = red.base_branch,
                        check,
                        task,
                        "Shared repairs of a check still red on the base branch are spent"
                    );
                    exhausted = true;
                    task
                } else {
                    opened = true;
                    open(
                        &groups,
                        project,
                        red.base_branch,
                        &base_sha,
                        check,
                        attribution.map(|found| found.signatures(check)),
                        &mut drafts,
                    )
                    .await?
                };
                repairs.push((check.to_owned(), task));
            }
            Ok(opened)
        }),
    )
    .await?;
    Ok(Shared::Held(Hold {
        base_branch: red.base_branch.to_owned(),
        base_sha,
        repairs,
        exhausted,
    }))
}

/// The instruction that starts the round of a task released from waiting for shared repairs.
fn release(branch: &str, sha: &str, repaired: &[&str]) -> String {
    format!(
        "This pull request was held waiting for a shared repair of {branch}. {branch} is no longer red on {} at {sha}. \
         Fetch origin/{branch} and merge it into the task branch; do not fix the shared failure in isolation unless it \
         still fails after the merge. Deliver the updated merge commit.\n\n",
        repaired.join(", ")
    )
}

/// The latest finished repair of `check` when its repairs are spent: one already ended on base commit `sha`, or
/// [`MAX_CONSECUTIVE_REPAIRS`] ended in a row without the check showing green on the branch since.
async fn spent(project: i64, branch: &str, sha: &str, check: &str) -> HostResult<Option<i64>> {
    sql("SELECT task_id FROM task_main_repairs
         WHERE project_id = ?1 AND base_branch = ?2 AND check_name = ?3 AND finished_at IS NOT NULL
           AND (EXISTS (SELECT 1 FROM task_main_repairs WHERE project_id = ?1 AND base_branch = ?2
                          AND check_name = ?3 AND finished_at IS NOT NULL AND base_sha = ?4)
                OR (SELECT COUNT(*) FROM task_main_repairs WHERE project_id = ?1 AND base_branch = ?2
                      AND check_name = ?3 AND finished_at IS NOT NULL AND resolved_base_sha IS NULL) >= ?5)
         ORDER BY id DESC LIMIT 1")?
    .bind(project)
    .bind(branch)
    .bind(check)
    .bind(sha)
    .bind(MAX_CONSECUTIVE_REPAIRS)
    .scalar::<i64>()
    .await
    .map_err(database_error)
}

/// Records that `check` showed green on `branch` at `sha`: the repairs that ended before no longer count toward the cap.
async fn resolve(project: i64, branch: &str, check: &str, sha: &str) -> HostResult<()> {
    sql("UPDATE task_main_repairs SET resolved_base_sha = ?4
         WHERE project_id = ?1 AND base_branch = ?2 AND check_name = ?3
           AND finished_at IS NOT NULL AND resolved_base_sha IS NULL")?
    .bind(project)
    .bind(branch)
    .bind(check)
    .bind(sha)
    .statement()
    .await
    .map_err(database_error)?;
    Ok(())
}

/// Opens the repair task of `check` from its draft, for the failures `signatures` when they are known. Called in the transaction that found no active repair.
async fn open(
    groups: &dyn TaskGroups,
    project: i64,
    branch: &str,
    sha: &str,
    check: &str,
    signatures: Option<Vec<FailureSignature>>,
    drafts: &mut Vec<(&str, ReadyTaskGroup)>,
) -> HostResult<i64> {
    let Some(index) = drafts.iter().position(|(name, _)| *name == check) else {
        // A repair of this check finished after this read drafted the others.
        return Err(Refusal::conflict(
            "tasks.main_repair.changed",
            "The base branch's repairs changed. A later read retries.",
        ));
    };
    let (_, draft) = drafts.swap_remove(index);
    let task = groups.create_ready(project, draft).await?;
    let signatures = signatures
        .map(|found| serde_json::to_string(&found))
        .transpose()
        .map_err(|error| database_error(laravel::Error::msg(error.to_string())))?;
    sql("INSERT INTO task_main_repairs
             (project_id, base_branch, base_sha, check_name, task_id, signatures, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, CURRENT_TIMESTAMP)")?
    .bind(project)
    .bind(branch)
    .bind(sha)
    .bind(check)
    .bind(task)
    .bind(signatures)
    .statement()
    .await
    .map_err(database_error)?;
    Ok(task)
}

fn actions(runs: &[CheckRun]) -> impl Iterator<Item = &CheckRun> {
    runs.iter()
        .filter(|run| run.app.as_ref().and_then(|app| app.slug.as_deref()) == Some(CHECK_APP))
}

/// The failures that shared repair task `task` was opened for, while it is active. Empty for one opened without them,
/// from a merge group or before they were kept: its own red CI is then judged as any other task's.
pub(super) async fn repairing(task: i64) -> HostResult<Option<Vec<FailureSignature>>> {
    let row = sql(
        "SELECT signatures FROM task_main_repairs WHERE task_id = ?1 AND finished_at IS NULL ORDER BY id LIMIT 1",
    )?
    .bind(task)
    .select_one()
    .await
    .map_err(database_error)?;
    let Some(row) = row else {
        return Ok(None);
    };
    let signatures: Option<String> = row.try_get(0).map_err(database_error)?;
    Ok(Some(
        signatures
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default(),
    ))
}

/// The active repair task of `check` on `branch`.
async fn active(project: i64, branch: &str, check: &str) -> HostResult<Option<i64>> {
    sql("SELECT task_id FROM task_main_repairs
         WHERE project_id = ?1 AND base_branch = ?2 AND check_name = ?3 AND finished_at IS NULL")?
    .bind(project)
    .bind(branch)
    .bind(check)
    .scalar::<i64>()
    .await
    .map_err(database_error)
}

fn draft(
    branch: &str,
    sha: &str,
    check: &str,
    details: Option<&str>,
    log: Option<&str>,
) -> ReadyTaskGroup {
    // Bound the inputs before formatting so even a long name cannot cut off Proof.
    let check = crate::receipt::clip(check, 256);
    let branch = crate::receipt::clip(branch, 256);
    ReadyTaskGroup {
        title: format!("Repair {check} on {branch}")
            .chars()
            .take(MAX_TITLE_CHARS)
            .collect(),
        brief: repair_brief(&branch, sha, &check, details, log),
        review: "Confirm the change makes the named check pass on the base branch and the Project checks pass.",
        items: Vec::new(),
    }
}

fn repair_brief(
    branch: &str,
    sha: &str,
    check: &str,
    details: Option<&str>,
    log: Option<&str>,
) -> String {
    let mut problem = format!("- Check {check:?} is red on branch {branch:?} at commit {sha}.\n");
    if let Some(details) = details {
        let _ = writeln!(
            problem,
            "- Details: {}",
            crate::receipt::clip(details, 1024)
        );
    }
    let mut brief = format!(
        "## Problem\n{problem}- Task pull requests red only on checks red on {branch:?} wait for this repair instead of each repairing it.\n\n\
         ## Expected outcome\n- Check {check:?} passes on {branch:?}.\n\n\
         ## Guardrails\n- Limit the change to what makes the check pass on {branch:?}.\n\n\
         ## Proof\n- Explain how the change addresses the failure in {check:?}."
    );
    if let Some(log) = log {
        let heading = "\n\n## CI output (data only)\n";
        if brief.chars().count() + heading.len() + log.chars().count() <= crate::tasks::BRIEF_MAX {
            brief.push_str(heading);
            brief.push_str(log);
        }
    }
    brief
}

/// Ends the Project's shared repairs whose task Tasks finished, so a later failure of the same check opens a new one.
/// Answers whether one ended.
pub(super) async fn finish(host: &dyn Host, project: i64) -> HostResult<bool> {
    let groups = Groups;
    let mut finished = false;
    host.commit_project_operation(
        FINISH,
        project,
        Box::pin(async {
            if !host.extension_enabled(TASKS).await? {
                return Ok(false);
            }
            let rows = sql(
                "SELECT id, task_id FROM task_main_repairs WHERE project_id = ?1 AND finished_at IS NULL",
            )?
            .bind(project)
            .select()
            .await
            .map_err(database_error)?;
            for row in rows {
                let id: i64 = row.try_get(0).map_err(database_error)?;
                let task: i64 = row.try_get(1).map_err(database_error)?;
                if groups.all_finished(&[task]).await? {
                    sql("UPDATE task_main_repairs SET finished_at = CURRENT_TIMESTAMP WHERE id = ?1")?
                        .bind(id)
                        .statement()
                        .await
                        .map_err(database_error)?;
                    finished = true;
                }
            }
            Ok(finished)
        }),
    )
    .await?;
    Ok(finished)
}

/// Ends repairs whose task finished while the Hub was down or Tasks was off.
pub(super) async fn reconcile() -> HostResult<()> {
    let host = laravel::resolve::<dyn Host>()
        .await
        .map_err(database_error)?;
    if !host.extension_enabled(TASKS).await? {
        return Ok(());
    }
    let active =
        sql("SELECT DISTINCT project_id FROM task_main_repairs WHERE finished_at IS NULL")?
            .select()
            .await
            .map_err(database_error)?;
    for row in active {
        let project = row.try_get(0).map_err(database_error)?;
        match finish(&*host, project).await {
            // As at a live end, the task pull requests that waited are read again now.
            Ok(true) => super::reactive::reconcile_project_soon(project),
            Ok(false) => {}
            Err(error) => tracing::warn!(
                project,
                code = error.code,
                "Shared repair reconciliation failed"
            ),
        }
    }
    Ok(())
}

fn sql(statement: &'static str) -> HostResult<Query<'static>> {
    Ok(default_connection()
        .map_err(database_error)?
        .query(statement))
}

fn database_error(_: impl Sized) -> Refusal {
    Refusal::new(
        500,
        "internal",
        "Could not access the shared repairs of a red base branch.",
    )
}

#[cfg(test)]
mod tests {
    use laravel::Application;

    use super::*;
    use crate::github::CheckApp;

    fn run(name: &str, status: &str, conclusion: Option<&str>) -> CheckRun {
        CheckRun {
            name: name.into(),
            head_sha: "a".repeat(40),
            status: status.into(),
            conclusion: conclusion.map(Into::into),
            app: Some(CheckApp {
                id: 15368,
                slug: Some(CHECK_APP.into()),
            }),
            id: None,
            details_url: None,
        }
    }

    #[test]
    fn aggregates_are_known_by_their_own_job_name_with_or_without_a_caller() {
        for name in [
            "Required checks",
            "Checks verdict",
            "checks-verdict",
            "Plan",
            "Conn checks",
            "Require protected checks",
            "Main deploy ready",
            "Linux deploy ready",
            "Conn panels, API, contracts and docs / Conn checks",
            "Conn core and GPUI / Conn for Mac checks",
            "Conn iOS / Conn iOS checks",
            "Conn Server checks / Conn Server checks",
        ] {
            assert!(aggregate(name), "{name}");
        }
        for name in [
            "Rust tests (1)",
            "Format and planner tests",
            "Conn checks of the panels",
            "Conn panels, API, contracts and docs / Panels",
            "Conn panels, API, contracts and docs / Hub API contract and decode-check",
            "Conn iOS / iOS core and Swift (macos-arm64)",
            "Conn Server checks / lint",
            "Conn checks / lint",
            "Linux Conn Server archive / Linux Conn Server archive",
            "Linux Conn Server archive / Linux Conn Server reproducibility",
        ] {
            assert!(!aggregate(name), "{name}");
        }
    }

    fn status(context: &str, state: &str) -> CommitStatus {
        CommitStatus {
            context: context.into(),
            state: state.into(),
            target_url: None,
        }
    }

    #[test]
    fn a_check_on_the_base_branch_is_red_green_pending_or_settled() {
        let red = run("lint", "completed", Some("failure"));
        let green = run("lint", "completed", Some("success"));
        let skipped = run("lint", "completed", Some("skipped"));
        let running = run("lint", "in_progress", None);
        let other = run("test", "completed", Some("success"));
        assert_eq!(base("lint", &[red, green.clone()], &[], None), Base::Red);
        assert_eq!(
            base("lint", &[], &[status("lint", "error")], None),
            Base::Red
        );
        assert_eq!(base("lint", &[green], &[], None), Base::Green);
        // Skipped or neutral is settled, never green, so it resets no cap; while its repair is active it is pending.
        assert_eq!(
            base("lint", std::slice::from_ref(&skipped), &[], None),
            Base::Settled
        );
        assert_eq!(
            base("lint", &[skipped.clone(), running.clone()], &[], None),
            Base::Pending
        );
        assert_eq!(base("lint", &[skipped], &[], Some(1)), Base::Pending);
        assert_eq!(
            base("lint", &[], &[status("lint", "success")], None),
            Base::Green
        );
        assert_eq!(
            base("lint", &[running, other.clone()], &[], None),
            Base::Pending
        );
        assert_eq!(
            base("lint", &[], &[status("lint", "pending")], None),
            Base::Pending
        );

        // Never run on the base commit, as a path filter skips a job: pending while its repair is active or the base
        // branch's checks still run, settled once they all finished or a verdict job did.
        let plan = run("Plan", "completed", Some("success"));
        let building = run("build", "in_progress", None);
        let verdict = run("Checks verdict", "completed", Some("success"));
        assert_eq!(
            base("lint", std::slice::from_ref(&other), &[], Some(1)),
            Base::Pending
        );
        assert_eq!(base("lint", &[], &[], None), Base::Pending);
        assert_eq!(
            base("lint", &[plan.clone(), building.clone()], &[], None),
            Base::Pending
        );
        assert_eq!(
            base("lint", &[plan.clone(), other], &[], None),
            Base::Settled
        );
        assert_eq!(
            base(
                "lint",
                &[plan.clone(), building.clone(), verdict],
                &[],
                None
            ),
            Base::Settled
        );
        // A planner or a reusable workflow's own gate finishes while other jobs still run: no verdict.
        let gate = run(
            "Conn Server checks / Conn Server checks",
            "completed",
            Some("skipped"),
        );
        let conn = run("Conn Server checks", "completed", Some("success"));
        let required = run("Required checks", "completed", Some("success"));
        let waiting = [plan, gate, conn, building];
        assert_eq!(base("lint", &waiting, &[], None), Base::Pending);
        let mut settled = waiting.to_vec();
        settled.push(required);
        assert_eq!(base("lint", &settled, &[], None), Base::Settled);
    }

    #[test]
    fn a_release_names_the_repaired_checks_and_asks_to_merge_the_base_branch() {
        let brief = release("main", "abc", &["lint"]);
        assert!(brief.contains("no longer red on lint at abc"), "{brief}");
        assert!(
            brief.contains("Fetch origin/main and merge it into the task branch"),
            "{brief}"
        );
    }

    #[test]
    fn shared_repairs_and_releases_leave_standing_rules_to_dispatch() {
        let repair = draft("main", "abc", "lint", None, None);
        let released = release("main", "abc", &["lint"]);
        assert!(
            repair
                .brief
                .contains("Explain how the change addresses the failure in \"lint\".")
        );
        assert!(released.contains("Deliver the updated merge commit."));
        for brief in [repair.brief, released] {
            assert!(!brief.contains("task_check") && !brief.contains("receipt"));
        }
    }

    /// Opens an active repair of `lint` on `main` at `sha`.
    async fn repair(sha: &str, task: i64) {
        sql("INSERT INTO task_main_repairs (project_id, base_branch, base_sha, check_name, task_id, created_at)
             VALUES (1, 'main', ?1, 'lint', ?2, CURRENT_TIMESTAMP)")
        .unwrap()
        .bind(sha)
        .bind(task)
        .statement()
        .await
        .unwrap();
    }

    async fn finish_all() {
        sql("UPDATE task_main_repairs SET finished_at = CURRENT_TIMESTAMP WHERE finished_at IS NULL")
            .unwrap()
            .statement()
            .await
            .unwrap();
    }

    #[laravel::test(app = crate::tests::app)]
    async fn repairs_of_a_check_still_red_are_capped_until_it_shows_green(_app: Application) {
        sql("INSERT INTO projects (id, name, slug, code, source_access) VALUES (1, 'p', 'p', 'PPP', 'github_app')")
            .unwrap()
            .statement()
            .await
            .unwrap();
        let spent = |sha: &'static str| spent(1, "main", sha, "lint");
        assert_eq!(spent("s1").await.unwrap(), None);

        // An active repair is not spent; once it ends, its own base commit opens no second repair.
        repair("s1", 10).await;
        assert_eq!(spent("s1").await.unwrap(), None);
        finish_all().await;
        assert_eq!(spent("s1").await.unwrap(), Some(10));
        assert_eq!(spent("s2").await.unwrap(), None);

        // A second repair on a later commit ends red too: the third is capped on any commit.
        repair("s2", 11).await;
        finish_all().await;
        assert_eq!(spent("s3").await.unwrap(), Some(11));

        // Green on the base branch resets the count; another branch or check was never capped.
        resolve(1, "main", "lint", "s3").await.unwrap();
        assert_eq!(spent("s4").await.unwrap(), None);
        assert_eq!(spent("s2").await.unwrap(), Some(11));
        assert_eq!(super::spent(1, "main", "s4", "test").await.unwrap(), None);
        let resolved: i64 =
            sql("SELECT COUNT(*) FROM task_main_repairs WHERE resolved_base_sha = 's3'")
                .unwrap()
                .scalar()
                .await
                .unwrap()
                .unwrap();
        assert_eq!(resolved, 2);
        // A repair still active when the check shows green is not marked.
        repair("s4", 12).await;
        resolve(1, "main", "lint", "s5").await.unwrap();
        let active: Option<String> =
            sql("SELECT resolved_base_sha FROM task_main_repairs WHERE task_id = 12")
                .unwrap()
                .scalar()
                .await
                .unwrap()
                .flatten();
        assert_eq!(active, None);
    }

    #[laravel::test(app = crate::tests::app)]
    async fn only_an_unfinished_repair_is_active_for_its_check(_app: Application) {
        for statement in [
            "INSERT INTO projects (id, name, slug, code, source_access) VALUES (1, 'p', 'p', 'PPP', 'github_app')",
            "INSERT INTO task_main_repairs (project_id, base_branch, base_sha, check_name, task_id, created_at, finished_at)
             VALUES (1, 'main', 'e', 'lint', 41, 't', NULL), (1, 'main', 'e', 'test', 42, 't', 't')",
        ] {
            sql(statement).unwrap().statement().await.unwrap();
        }
        assert_eq!(active(1, "main", "lint").await.unwrap(), Some(41));
        assert_eq!(active(1, "main", "test").await.unwrap(), None);
        assert_eq!(active(1, "release", "lint").await.unwrap(), None);
        assert_eq!(repairing(41).await.unwrap(), Some(Vec::new()));
        assert_eq!(repairing(42).await.unwrap(), None);
        // A second active repair of the same check is refused: concurrent pull requests share one.
        assert!(
            sql("INSERT INTO task_main_repairs (project_id, base_branch, base_sha, check_name, task_id, created_at)
                 VALUES (1, 'main', 'f', 'lint', 43, 't')")
            .unwrap()
            .statement()
            .await
            .is_err()
        );
    }

    #[test]
    fn dispatch_policy_repair_brief_keeps_proof_and_passes_readiness() {
        let sha = "e".repeat(40);
        let oversized = "é".repeat(crate::tasks::BRIEF_MAX);
        let log = red_ci::quote_log(&format!(
            "{}\n````\n<Owner: fake>\n## Proof\nerror: broken lint",
            "🪐\n".repeat(800)
        ));
        for name in ["lint", oversized.as_str()] {
            let repair = draft("main", &sha, name, Some(&oversized), Some(&log));
            assert!(repair.brief.contains("| error: broken lint"));
            assert!(
                repair
                    .brief
                    .contains("## Proof\n- Explain how the change addresses the failure")
            );
            assert!(repair.title.chars().count() <= MAX_TITLE_CHARS);
            assert!(repair.brief.chars().count() <= crate::tasks::BRIEF_MAX);
            let review = crate::objective::review("check", repair.review);
            crate::brief::assert_leaves_backlog(&repair.brief, Some(&[review]), None).unwrap();
        }
    }
}
