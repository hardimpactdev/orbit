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
    ci::{FailedCheckRun, FailedJob, FailureSignature},
    task_groups::{ReadyTaskGroup, TaskGroups},
};

use orbit_proto::instance_check::Commit;

use super::{
    TASKS,
    attribution::Attribution,
    github_error, ownership,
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
const AGGREGATES: [&str; 11] = [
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
    /// The task waited for shared repairs and the base branch no longer fails its checks that way: what became of it.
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
        // No task repairs what an external service failed, whatever the other checks need.
        .filter(|check| !attribution.is_some_and(|found| found.only_service(check)))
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
        return Ok(if refusal != Some(MAIN_RED) {
            Shared::Own
        } else if states.contains(&Base::Pending) {
            Shared::Settling
        } else {
            Shared::Released(release(red.base_branch, &base_sha, &checks, &states))
        });
    }

    // Read the base branch's jobs before the transaction: its own failures decide who repairs what, not only those that
    // this pull request shows too.
    let mut reads = Vec::with_capacity(checks.len());
    for &check in &checks {
        let run = actions(&runs).find(|run| run.name == check && run.failed());
        reads.push(read_base(host, red, attribution, &base_sha, check, run).await);
    }
    // Nobody repairs what these very jobs show and was proven to come from outside. A check with nothing else is judged as
    // the pull request's own.
    let mut open = Vec::with_capacity(reads.len());
    for read in reads {
        let known = read.failures.as_ref().is_some_and(|all| !all.is_empty());
        if !known || !read.repairable(project).await?.failures.is_empty() {
            open.push(read);
        }
    }
    let reads = open;
    if reads.is_empty() {
        return Ok(Shared::Own);
    }
    let mut repairs = Vec::with_capacity(checks.len());
    let mut exhausted = false;
    // One transaction on the Hub's one connection: concurrent pull requests never open a second repair.
    host.commit_project_operation(
        OPEN,
        project,
        Box::pin(async {
            let mut opened = false;
            for read in &reads {
                let base = BaseTip {
                    project,
                    branch: red.base_branch,
                    sha: &base_sha,
                };
                let settled = settle(&base, read, red.repository).await?;
                opened |= settled.opened;
                exhausted |= settled.exhausted;
                repairs.extend(
                    settled
                        .tasks
                        .into_iter()
                        .map(|task| (read.check.to_owned(), task)),
                );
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
fn release(branch: &str, sha: &str, checks: &[&str], states: &[Base]) -> String {
    let repaired: Vec<&str> = checks
        .iter()
        .zip(states)
        .filter(|(_, state)| **state != Base::Red)
        .map(|(check, _)| *check)
        .collect();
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

/// The tip of a red base branch.
struct BaseTip<'a> {
    project: i64,
    branch: &'a str,
    sha: &'a str,
}

/// What fails in one red check of the base branch, read before its repairs open.
struct Read<'a> {
    check: &'a str,
    job: Option<u64>,
    details: Option<String>,
    log: Option<String>,
    /// The failures that a repository change can repair. `None` when nothing names them.
    failures: Option<Vec<FailureSignature>>,
    /// Whether the job's own log names every failure of it, and an external service none.
    whole: bool,
}

/// What of a red job needs a repair, and whether something else in it does not.
struct Repairable {
    failures: Vec<FailureSignature>,
    outside: bool,
}

impl Read<'_> {
    /// The failures that still need a repair: not those that this very job was the evidence for when they were proven to come
    /// from outside the repository.
    async fn repairable(&self, project: i64) -> HostResult<Repairable> {
        let mut failures = Vec::new();
        let mut outside = false;
        for signature in self.failures.iter().flatten() {
            let proven = match self.job {
                Some(job) => ownership::outside_on_base(project, signature, job).await?,
                None => false,
            };
            if proven {
                outside = true;
            } else {
                failures.push(signature.clone());
            }
        }
        Ok(Repairable { failures, outside })
    }
}

/// Reads the job behind `run`, the red check `check` of the base branch's tip `sha`. Its own failures count beside those of
/// the pull request, which can show fewer of them.
async fn read_base<'a>(
    host: &dyn Host,
    red: &RedCi<'_>,
    attribution: Option<&Attribution>,
    sha: &str,
    check: &'a str,
    run: Option<&CheckRun>,
) -> Read<'a> {
    let project = red.repository.project;
    let job = run.and_then(CheckRun::job);
    let (mut failed, mut log) = (None, None);
    if let (Some(repository), Some(job)) = (red.repository_id, job) {
        failed = failed_job(host, project, repository, sha, run, job).await;
        log = Some(red_ci::job_log(host, project, repository, job).await);
    }
    let own = failed
        .iter()
        .flat_map(|job| &job.failures)
        .collect::<Vec<_>>();
    let mut failures: Vec<FailureSignature> = own
        .iter()
        .filter(|failure| failure.outage.is_none())
        .map(|failure| failure.signature.clone())
        .collect();
    for signature in attribution.map_or_default(|found| found.signatures(check)) {
        if !failures.contains(&signature) {
            failures.push(signature);
        }
    }
    Read {
        check,
        job,
        details: run.and_then(|run| run.details_url.clone()),
        log,
        whole: failed.as_ref().is_some_and(|job| job.complete)
            && own.iter().all(|failure| failure.outage.is_none()),
        failures: (failed.is_some() || attribution.is_some()).then_some(failures),
    }
}

async fn failed_job(
    host: &dyn Host,
    project: i64,
    repository: u64,
    sha: &str,
    run: Option<&CheckRun>,
    job: u64,
) -> Option<FailedJob> {
    let check = run?;
    let read = host
        .github_failed_attempt(
            project,
            repository,
            Commit::parse(sha)?,
            check.workflow_run()?,
            vec![FailedCheckRun {
                job,
                name: check.name.clone(),
                conclusion: check.conclusion.clone()?,
            }],
        )
        .await
        .ok()?;
    read.jobs.into_iter().next()
}

/// Who repairs one red check.
#[derive(Default)]
struct Settled {
    tasks: Vec<i64>,
    opened: bool,
    exhausted: bool,
}

/// Gives each failure of a red check its one task. A failure that a task repairs already ([`ownership`]) stays there. The
/// others get one new task, also beside the check's active repair, and there is none when each has its own. The check's row
/// keeps only the failures of the task it names, so no two tasks repair the same one.
async fn settle(
    base: &BaseTip<'_>,
    read: &Read<'_>,
    repository: &super::Repository,
) -> HostResult<Settled> {
    let needed = read.repairable(base.project).await?;
    if needed.failures.is_empty() && needed.outside {
        return Ok(Settled::default());
    }
    let settled = assign(base, read, &needed, repository).await?;
    if let Some(job) = read.job {
        for signature in &needed.failures {
            ownership::saw_on_base(base.project, signature, job).await?;
        }
    }
    Ok(settled)
}

/// [`settle`] for what needs a repair.
async fn assign(
    base: &BaseTip<'_>,
    read: &Read<'_>,
    needed: &Repairable,
    repository: &super::Repository,
) -> HostResult<Settled> {
    let project = base.project;
    // Whether the job shows nothing else.
    let whole = read.whole && !needed.outside;
    let mut settled = Settled::default();
    let mut taken = Vec::new();
    let mut free = Vec::new();
    for signature in &needed.failures {
        match ownership::owner_of(project, signature).await? {
            Some(task) => taken.push((signature.clone(), task)),
            None => free.push(signature.clone()),
        }
    }
    for &(_, task) in &taken {
        if !settled.tasks.contains(&task) {
            settled.tasks.push(task);
        }
    }
    let named = !taken.is_empty() || !free.is_empty();
    if let Some(task) = active(project, base.branch, read.check).await? {
        if !settled.tasks.contains(&task) {
            settled.tasks.push(task);
        }
        // A row without failures is a repair of the whole check.
        if row_failures(project, base.branch, read.check)
            .await?
            .is_none()
        {
            return Ok(settled);
        }
        let mut fresh = Vec::new();
        for signature in free {
            if ownership::left_open(project, &signature).await? {
                // Its own repair ended without landing. A person starts the next one.
                settled.exhausted = true;
            } else {
                fresh.push(signature);
            }
        }
        if !fresh.is_empty() {
            let seen = format!(
                "is red in check {:?} on branch {:?} at commit {}{}",
                crate::receipt::clip(read.check, 256),
                crate::receipt::clip(base.branch, 256),
                base.sha,
                read.details
                    .as_deref()
                    .map_or_default(|url| format!(": {}", crate::receipt::clip(url, 1024))),
            );
            let task = ownership::open_for_base(repository, &fresh, &seen).await?;
            settled.tasks.push(task);
            settled.opened = true;
        }
        return Ok(settled);
    }
    if named && free.is_empty() {
        let owner = taken[0].1;
        let failures = taken
            .iter()
            .filter(|(_, task)| *task == owner)
            .map(|(signature, _)| signature.clone())
            .collect();
        record(base, read.check, owner, Some(failures)).await?;
        settled.opened = true;
        return Ok(settled);
    }
    if let Some(task) = spent(project, base.branch, base.sha, read.check).await? {
        // The task stays held, so pull requests the failure does not concern spend no rounds on it.
        tracing::warn!(
            project,
            branch = base.branch,
            check = read.check,
            task,
            "Shared repairs of a check still red on the base branch are spent"
        );
        settled.exhausted = true;
        settled.tasks.push(task);
        return Ok(settled);
    }
    // What nobody can name in full may include a failure that another task repairs.
    let mut others = taken;
    if !whole {
        for (signature, task) in ownership::owned_in_job(project, read.check).await? {
            if !others.iter().any(|(known, _)| *known == signature) {
                others.push((signature, task));
            }
        }
    }
    let shared = !others.is_empty() || !whole;
    let draft = draft(
        base.branch,
        base.sha,
        read.check,
        // The job's output can show what is not this repair's.
        (
            read.details.as_deref(),
            read.log
                .as_deref()
                .filter(|_| !(shared && (named || !others.is_empty()))),
        ),
        // A repair of known failures is about those alone from the start: the check can gain others while it works.
        (named || !others.is_empty()).then_some((&free[..], &others[..])),
    );
    let task = Groups.create_ready(project, draft).await?;
    ownership::hand_over(project, &free, task).await?;
    record(base, read.check, task, named.then_some(free)).await?;
    settled.tasks.push(task);
    settled.opened = true;
    Ok(settled)
}

/// The failures of the check's active repair; `None` when it was opened for the whole check.
async fn row_failures(
    project: i64,
    branch: &str,
    check: &str,
) -> HostResult<Option<Vec<FailureSignature>>> {
    let text = sql("SELECT signatures FROM task_main_repairs
         WHERE project_id = ?1 AND base_branch = ?2 AND check_name = ?3 AND finished_at IS NULL")?
    .bind(project)
    .bind(branch)
    .bind(check)
    .scalar::<Option<String>>()
    .await
    .map_err(database_error)?
    .flatten();
    Ok(text.map(|text| opened_for(Some(text))))
}

/// Records `task` as the active repair of `check`, for `failures` when they are known.
async fn record(
    base: &BaseTip<'_>,
    check: &str,
    task: i64,
    failures: Option<Vec<FailureSignature>>,
) -> HostResult<()> {
    let failures = failures
        .map(|found| serde_json::to_string(&found))
        .transpose()
        .map_err(|error| database_error(laravel::Error::msg(error.to_string())))?;
    sql("INSERT INTO task_main_repairs
             (project_id, base_branch, base_sha, check_name, task_id, signatures, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, CURRENT_TIMESTAMP)")?
    .bind(base.project)
    .bind(base.branch)
    .bind(base.sha)
    .bind(check)
    .bind(task)
    .bind(failures)
    .statement()
    .await
    .map_err(database_error)?;
    Ok(())
}

fn actions(runs: &[CheckRun]) -> impl Iterator<Item = &CheckRun> {
    runs.iter()
        .filter(|run| run.app.as_ref().and_then(|app| app.slug.as_deref()) == Some(CHECK_APP))
}

/// The failures that repair task `task` works on: those a red base branch opened it for, while it is active, and every
/// repeated failure it owns ([`ownership`]). `None` for a task that repairs nothing shared. Empty for one opened without
/// them, from a merge group or before they were kept: its own red CI is then judged as any other task's.
pub(super) async fn repairing(task: i64) -> HostResult<Option<Vec<FailureSignature>>> {
    let rows = sql(
        "SELECT signatures FROM task_main_repairs WHERE task_id = ?1 AND finished_at IS NULL ORDER BY id",
    )?
    .bind(task)
    .select()
    .await
    .map_err(database_error)?;
    let owned = ownership::owned(task).await?;
    if rows.is_empty() && owned.is_empty() {
        return Ok(None);
    }
    let mut failures = owned;
    for row in rows {
        failures.extend(opened_for(row.try_get(0).map_err(database_error)?));
    }
    Ok(Some(failures))
}

fn opened_for(signatures: Option<String>) -> Vec<FailureSignature> {
    signatures
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

/// The open task that repairs the base branch for `signature` already.
pub(super) async fn covering(
    project: i64,
    signature: &FailureSignature,
) -> HostResult<Option<i64>> {
    let rows = sql(
        "SELECT m.task_id, m.signatures, m.check_name FROM task_main_repairs m JOIN tasks t ON t.id = m.task_id
         WHERE m.project_id = ?1 AND m.finished_at IS NULL AND t.ended_at IS NULL ORDER BY m.id",
    )?
    .bind(project)
    .select()
    .await
    .map_err(database_error)?;
    for row in rows {
        let failures: Option<String> = row.try_get(1).map_err(database_error)?;
        // One that names no failure repairs the whole check.
        let check: String = row.try_get(2).map_err(database_error)?;
        let covers = match failures {
            Some(text) => opened_for(Some(text)).contains(signature),
            None => FailureSignature::stable_job(&check) == signature.job,
        };
        if covers {
            return row.try_get(0).map(Some).map_err(database_error);
        }
    }
    Ok(None)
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

/// `only` splits a check whose other failures have repairs already: the failures of this repair, and the others with
/// their tasks.
type Split<'a> = Option<(&'a [FailureSignature], &'a [(FailureSignature, i64)])>;

fn draft(
    branch: &str,
    sha: &str,
    check: &str,
    read: (Option<&str>, Option<&str>),
    only: Split<'_>,
) -> ReadyTaskGroup {
    // Bound the inputs before formatting so even a long name cannot cut off Proof.
    let check = crate::receipt::clip(check, 256);
    let branch = crate::receipt::clip(branch, 256);
    ReadyTaskGroup {
        title: format!("Repair {check} on {branch}")
            .chars()
            .take(MAX_TITLE_CHARS)
            .collect(),
        brief: repair_brief(&branch, sha, &check, read, only),
        review: if only.is_some() {
            "Confirm the change removes the failures listed here from the base branch and the Project checks pass. Any other failure of the check has a repair task of its own, so do not ask for it here."
        } else {
            "Confirm the change makes the named check pass on the base branch and the Project checks pass."
        },
        items: only
            .iter()
            .flat_map(|(failures, _)| failures.iter())
            .map(|failure| format!("- {}", crate::receipt::clip(&failure.name(), 320)))
            .collect(),
    }
}

fn repair_brief(
    branch: &str,
    sha: &str,
    check: &str,
    (details, log): (Option<&str>, Option<&str>),
    only: Split<'_>,
) -> String {
    const SHOWN: usize = 8;
    let named =
        |failure: &FailureSignature| format!("{:?}", crate::receipt::clip(&failure.name(), 256));
    let mut problem = format!("- Check {check:?} is red on branch {branch:?} at commit {sha}.\n");
    if let Some(details) = details {
        let _ = writeln!(
            problem,
            "- Details: {}",
            crate::receipt::clip(details, 1024)
        );
    }
    let (outcome, limit) = match only {
        None => (
            format!("Check {check:?} passes on {branch:?}."),
            format!("Limit the change to what makes the check pass on {branch:?}."),
        ),
        Some((failures, others)) => {
            let list: Vec<_> = failures.iter().take(SHOWN).map(named).collect();
            let elsewhere: Vec<_> = others
                .iter()
                .take(SHOWN)
                .map(|(failure, task)| format!("{} (task {task})", named(failure)))
                .collect();
            let outcome = if list.is_empty() {
                format!(
                    "What fails check {check:?} on {branch:?} beside the failures that other tasks repair is gone."
                )
            } else {
                let more = match failures.len().saturating_sub(SHOWN) {
                    0 => String::new(),
                    more => format!(" and {more} more that the objective lists"),
                };
                format!(
                    "These failures of check {check:?} are gone from {branch:?}: {}{more}.",
                    list.join(", ")
                )
            };
            let rest = if elsewhere.is_empty() {
                "Any other failure of the check, also a later one, has a repair of its own."
                    .to_owned()
            } else {
                format!(
                    "Any other failure of the check, also a later one, has a repair of its own. Other tasks repair these, so leave them alone: {}.",
                    elsewhere.join(", ")
                )
            };
            (outcome, format!("Limit the change to that. {rest}"))
        }
    };
    let mut brief = format!(
        "## Problem\n{problem}- Task pull requests red only on checks red on {branch:?} wait for this repair instead of each repairing it.\n\n\
         ## Expected outcome\n- {outcome}\n\n\
         ## Guardrails\n- {limit}\n\n\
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
            "Linux Station archive / Linux Station archive",
            "Linux Station archive / Linux Station reproducibility",
            "Linux Conn Server archive / Linux Conn Server archive",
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
        let brief = release("main", "abc", &["lint", "test"], &[Base::Green, Base::Red]);
        assert!(brief.contains("no longer red on lint at abc"), "{brief}");
        assert!(
            brief.contains("Fetch origin/main and merge it into the task branch"),
            "{brief}"
        );
    }

    #[test]
    fn shared_repairs_and_releases_leave_standing_rules_to_dispatch() {
        let repair = draft("main", "abc", "lint", (None, None), None);
        let released = release("main", "abc", &["lint"], &[Base::Green]);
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
            let repair = draft("main", &sha, name, (Some(&oversized), Some(&log)), None);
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
