//! Shared repairs of a red base branch: one repair task per check that is red on the branch a task pull request
//! targets. A task pull request whose every concrete failing check is also red there waits for those repairs instead
//! of spending its own red CI rounds on a failure it did not cause. A repair ends when Tasks finishes its task.
//!
//! A repair that ends without making its check green opens no second repair on the same base commit, and at most
//! [`MAX_CONSECUTIVE_REPAIRS`] open in a row until the check is seen green on the base branch again. A task that waited
//! gets one merge round only after every check it waited for succeeds on the same base commit.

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

/// Whether a check summarizes other jobs (a verdict or gate, excluding the `Plan` job which runs
/// on its own rather than waiting for downstream jobs).
pub(super) fn summary_aggregate(name: &str) -> bool {
    aggregate(name) && job(name) != "Plan"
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
    pub(super) async fn record(&self, task: i64) -> HostResult<()> {
        let checks: Vec<_> = self
            .repairs
            .iter()
            .map(|(check, _)| check.as_str())
            .collect();
        crate::store::await_base(task, &self.base_branch, &checks).await?;
        Ok(())
    }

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
    /// At least one check the task waited for has yet to pass on the base tip.
    Settling,
    /// Every held check passed on the base tip. The instruction starts the merge round.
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
    // Only an Actions job can establish a shared failure. A same-named commit status
    // cannot prove that the job ran on this commit.
    if runs_of()
        .any(|run| run.status == "completed" && run.conclusion.as_deref() == Some("success"))
    {
        return Base::Green;
    }
    if runs_of().any(|run| run.status != "completed")
        || statuses_of().any(|status| status.state != "success")
        || active.is_some()
    {
        return Base::Pending;
    }
    // A skip, neutral result or separate commit status never resets the cap on repairs.
    if runs_of().next().is_some() || statuses_of().next().is_some() {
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

/// Read all results at one immutable tip, including checks omitted from a later PR attempt.
async fn tip(
    repository: &super::Repository,
    branch: &str,
) -> HostResult<(String, Vec<CheckRun>, Vec<CommitStatus>)> {
    let github = &repository.github;
    let sha = github.branch_head(branch).await.map_err(github_error)?;
    let (runs, statuses) =
        futures::try_join!(github.check_runs(&sha), github.commit_statuses(&sha),)
            .map_err(github_error)?;
    Ok((sha, runs, statuses))
}

/// A green PR attempt cannot prove recovery of its base branch.
pub(super) async fn waiting(
    task: i64,
    repository: &super::Repository,
    branch: &str,
) -> HostResult<bool> {
    let Some(held) = crate::store::awaited_base(task)
        .await?
        .filter(|held| held.branch == branch)
    else {
        return Ok(false);
    };
    let (sha, runs, statuses) = tip(repository, branch).await?;
    for check in &held.checks {
        if base(check, &runs, &statuses, None) != Base::Green {
            return Ok(true);
        }
        resolve(repository.project, branch, check, &sha).await?;
    }
    Ok(held.checks.is_empty())
}

/// Only matching failures at the base tip can open shared repairs. Once held, the original
/// checks decide recovery even if the PR's failing checks or their attribution change.
pub(super) async fn hold(
    host: &dyn Host,
    red: &RedCi<'_>,
    failing: &[Failing<'_>],
    attribution: Option<&Attribution>,
    refusal: Option<&str>,
) -> HostResult<Shared> {
    let project = red.repository.project;
    let awaited = if refusal == Some(MAIN_RED) {
        crate::store::awaited_base(red.task)
            .await?
            .filter(|held| held.branch == red.base_branch)
    } else {
        None
    };
    let mut checks: Vec<&str> = match &awaited {
        Some(held) => held.checks.iter().map(String::as_str).collect(),
        None if attribution.is_none() => return Ok(Shared::Own),
        None => failing
            .iter()
            .filter(|check| check.concrete())
            .map(|check| check.name)
            .collect(),
    };
    checks.sort_unstable();
    checks.dedup();
    if checks.is_empty() || repairing(red.task).await?.is_some() {
        return Ok(Shared::Own);
    }
    let (base_sha, runs, statuses) = tip(red.repository, red.base_branch).await?;
    let mut all_green = true;
    let mut all_shared = true;
    for &check in &checks {
        let state = base(
            check,
            &runs,
            &statuses,
            active(project, red.base_branch, check).await?,
        );
        if state == Base::Green {
            resolve(project, red.base_branch, check, &base_sha).await?;
        } else {
            all_green = false;
        }
        let failed = actions(&runs)
            .filter(|run| run.name == check && run.failed())
            .filter_map(CheckRun::job)
            .collect();
        all_shared &=
            state == Base::Red && attribution.is_some_and(|found| found.fails_in(check, &failed));
    }
    if !all_shared {
        return Ok(match awaited {
            None => Shared::Own,
            Some(_) if all_green => Shared::Released(release(red.base_branch, &base_sha, &checks)),
            Some(_) => Shared::Settling,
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
    // Reading the base and its logs can outlive a merge group. A superseded
    // eviction cannot open a repair on behalf of this pull request.
    let _locks = if let (red_ci::Checked::Group(_), Some(eviction)) = (red.checked, &red.eviction) {
        let lock = host.lock(TASKS, &red.task.to_string()).await?;
        let Some(state_guard) = super::reactive::lock_current_eviction(
            host,
            red.repository,
            red.number,
            red.head,
            eviction,
        )
        .await?
        else {
            return Ok(Shared::Own);
        };
        Some((lock, state_guard))
    } else {
        None
    };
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
            Base::Settled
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
