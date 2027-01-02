//! One level-triggered reconciliation of a pull request (`task/publish-and-merge`): every signed GitHub delivery, a
//! task's publication and a periodic tick read the live pull request and act on what GitHub shows now, never on what the
//! delivery said. A dropped webhook, or a mergeability GitHub computed after the last event, is found by the next tick.

use std::{collections::BTreeSet, sync::Arc};

use orbit_extension::{
    TaskPullRequest,
    task_merge::{ConflictCheck, FailedCheck, MergeEvent, TaskPublicationMatch, is_orbit},
    task_pull_requests::TaskPullRequests,
};
use orbit_hub_operations::task::TaskObjective;
use orbit_proto::instance_check::Commit;

use super::{
    Author, Ci, CiGate, Error, Host, HostLock, HostResult, PullRequest, QueueState, Refusal,
    Repository, TASKS, TRUSTED_AUTHOR_ID, TaskReviews, admissible, admission_queue, auto_merge,
    auto_merge_enabled, auto_merge_projects, check_direct_merge_base, ci_not_green,
    clear_merge_refused, conflicted, connected_repository, default_branch, dependency_group,
    direct_merge, eligible_with, enqueue, eviction, flag_merge_refused, github_error,
    is_permanent_merge_refusal_code, orbit, outside_author, outside_task, queue_state,
    red_ci::{Checked, Early, Red, RedCi, TrustedReviewers},
    resolve_services, state,
    state::FirstCi,
};
use crate::{
    github::{Review, workflow_run},
    maintenance::observe::{self, Push},
    model::HoldReason,
    problem::{self, Decision},
    workflow::CiOutcome,
};

/// Refusals recorded on the task as `last_admission_refusal`: each says why its pull request is not in the queue.
pub(crate) const RECORDED: [&str; 24] = [
    "tasks.pr_merge.auto_merge_off",
    "tasks.pr_merge.outside_author",
    "tasks.pr_merge.outside_task",
    "tasks.pr_merge.not_ready",
    "tasks.pr_merge.conflict",
    "tasks.pr_merge.review_required",
    "tasks.pr_merge.failed_check",
    "tasks.pr_merge.manually_dequeued",
    "tasks.pr_merge.direct_merge_refused",
    "tasks.pr_merge.enqueue_refused",
    "tasks.pr_merge.dequeue_pending",
    "tasks.pr_merge.ci_not_green",
    "tasks.pr_merge.dependency_waiting",
    "tasks.pr_merge.merge_queue_unavailable",
    "tasks.pr_merge.ci_infra_failure",
    super::repairs::MAIN_RED,
    super::retry::CI_RETRY,
    super::retry::CI_REPEATED,
    orbit::PROJECT,
    orbit::BASE,
    orbit::DEFAULT,
    orbit::QUEUE,
    orbit::POLICY,
    orbit::UNREAD,
];

/// Whether a red CI eviction recorded without its merge group starts the head's eviction round on this read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Veto {
    /// A tick, a publication or a destroyed group: any group GitHub names is recorded by now.
    Now,
    /// Another delivery, such as the dequeue itself: the destroyed group may still name the checks that failed.
    Later,
}

/// Refusals that mean the merge queue has nothing to do here.
const IDLE: [&str; 2] = ["extension.disabled", "source.github_app_required"];

impl Ci {
    /// The first check run or commit status that finished red.
    pub(super) fn failure(&self) -> Option<FailedCheck> {
        self.runs
            .iter()
            .find(|run| run.failed())
            .map(|run| FailedCheck {
                name: run.name.clone(),
                id: run.id,
                run: run.workflow_run(),
            })
            .or_else(|| {
                self.statuses
                    .iter()
                    .find(|status| matches!(status.state.as_str(), "failure" | "error"))
                    .map(|status| FailedCheck {
                        name: status.context.clone(),
                        id: None,
                        run: status.target_url.as_deref().and_then(workflow_run),
                    })
            })
    }
}

pub(super) async fn github_event(project: i64, event: MergeEvent) -> HostResult<usize> {
    let (host, reviews) = resolve_services().await?;
    if !conflicts_enabled(&*host).await? {
        return Ok(0);
    }
    if let MergeEvent::Push {
        branch,
        default_branch,
        before,
        head,
        pushed_at,
    } = &event
    {
        let push = Push {
            branch,
            default_branch: default_branch.as_deref(),
            before: before.as_ref(),
            head,
            pushed_at: *pushed_at,
        };
        observe::pushed(project, &push).await?;
    }
    let auto_merge = auto_merge(&*host, project).await?;
    // Tasks already read the merge from the delivery itself: without `auto_merge` there is no group to advance.
    if !auto_merge && matches!(event, MergeEvent::Merged { .. }) {
        return Ok(0);
    }
    let (published, mut standalone) = concerned(&*host, &*reviews, project, &event).await?;
    if matches!(event, MergeEvent::ChecksRunning { .. }) {
        let mut acted = 0;
        for &(task, number) in &published {
            acted +=
                usize::from(refresh_running_checks(&host, &reviews, project, task, number).await?);
        }
        return Ok(acted);
    }
    if !auto_merge {
        standalone.clear();
    }
    if matches!(event, MergeEvent::Enqueued { .. }) {
        observe_enqueued(&host, &reviews, project, &published, &standalone).await?;
        return Ok(0);
    }
    let recorded = record(&*host, &*reviews, project, &event, &published, &standalone).await?;
    if recorded == RecordOutcome::GroupRejected {
        return Ok(0);
    }
    let named = match &event {
        MergeEvent::Checks {
            head,
            failed: Some(failed),
            ..
        } => Some((head, failed)),
        _ => None,
    };
    let veto = if recorded == RecordOutcome::GroupAccepted {
        Veto::Now
    } else {
        Veto::Later
    };

    let mut acted = 0;
    let tasks = published.iter().map(|&(task, number)| (Some(task), number));
    for (task, number) in tasks.chain(standalone.iter().map(|&number| (None, number))) {
        acted += usize::from(
            reconcile_delivery(&host, &reviews, project, task, number, named, veto).await?,
        );
    }
    // Last, so a failed queue read holds up no reaction; the failed delivery comes again.
    if let MergeEvent::Dequeued { reason, .. } = &event
        && !matches!(reason.as_deref(), Some("MERGE" | "ALREADY_MERGED"))
    {
        for &(task, number) in &published {
            dequeued(&*host, project, task, number).await?;
        }
    }
    Ok(acted)
}

/// Ends the task's recorded merge queue admission once GitHub shows its pull request open and out of the queue. A
/// failed delivery may come again up to a day later: by then the pull request may be queued again or merged, and the
/// admission recorded is no longer the one that delivery ended.
async fn dequeued(host: &dyn Host, project: i64, task: i64, number: u64) -> HostResult<()> {
    // Read before GitHub: an admission recorded meanwhile is a newer one.
    let Some(admitted) = crate::publish::admitted(task).await? else {
        return Ok(());
    };
    let repository = match connected_repository(host, project).await {
        Err(refusal) if IDLE.contains(&refusal.code) => return Ok(()),
        repository => repository?,
    };
    let pull = match repository.pull_any(number).await {
        Err(refusal) if refusal.code == outside_task().code => return Ok(()),
        pull => pull?,
    };
    if pull.merged || pull.state != "open" {
        return Ok(());
    }
    let head = commit(&pull.head.sha)?;
    if queue_state(&repository, &pull, &head).await? != QueueState::Queued {
        crate::publish::end_admission(task, &admitted).await?;
    }
    Ok(())
}

/// Refreshes live CI for `task` on a check-start or rerun delivery, only when SQLite shows hosted-CI
/// `check_failed` attention or an unconfirmed `claimed` retry. Takes a per-task lock and re-checks
/// before contacting GitHub so bursts of `check_run` `created` deliveries cost at most one read.
async fn refresh_running_checks(
    host: &Arc<dyn Host>,
    reviews: &Arc<dyn TaskReviews>,
    project: i64,
    task: i64,
    number: u64,
) -> HostResult<bool> {
    let Some(published) = publication(&**reviews, project, task)
        .await?
        .filter(|pr| pr.number == number)
    else {
        return Ok(false);
    };
    if !super::route::wants_running_refresh(project, task, number, &published.commit).await? {
        return Ok(false);
    }
    let _lock = host
        .lock(TASKS, &format!("pulls:checks-running:{task}"))
        .await?;
    let Some(published) = publication(&**reviews, project, task)
        .await?
        .filter(|pr| pr.number == number)
    else {
        return Ok(false);
    };
    if !super::route::wants_running_refresh(project, task, number, &published.commit).await? {
        return Ok(false);
    }
    let repository = match connected_repository(&**host, project).await {
        Err(refusal) if IDLE.contains(&refusal.code) => return Ok(false),
        repository => repository?,
    };
    let (pull, head, recorded) = {
        let _lock = host.lock(TASKS, &state_lock(project, number)).await?;
        let pull = match repository.pull_any(number).await {
            Err(refusal) if refusal.code == outside_task().code => return Ok(false),
            pull => pull?,
        };
        if pull.merged || pull.state != "open" {
            return Ok(false);
        }
        let head = commit(&pull.head.sha)?;
        if head != published.commit {
            return Ok(false);
        }
        let recorded = observe(&repository, &pull, &head).await?;
        (pull, head, recorded)
    };
    let eviction = recorded
        .evicted_group(&head)
        .map(commit)
        .transpose()?
        .map(|group| EvictionCycle {
            cycle: recorded.queue_cycle,
            group: Some(group),
        });
    let target = super::route::Target {
        eviction: false,
        task,
        number,
        head: &head,
        repository: &repository,
    };
    let refreshed = match Box::pin(super::route::refresh(
        &**host,
        target,
        &pull.base.name,
        eviction.as_ref(),
        super::route::RefreshTrigger::ChecksRunning,
    ))
    .await
    {
        Err(unread) if unread.code == orbit::UNREAD => {
            return Box::pin(policy_unread(
                host,
                reviews,
                &repository,
                task,
                &pull,
                unread,
            ))
            .await;
        }
        refreshed => refreshed?,
    };
    orbit::policy_read(&**reviews, &repository, task).await?;
    if refreshed || eviction.is_none() || pull.draft {
        return Ok(refreshed);
    }
    // On an evicted merge group with a still-failing check and an unconfirmed `claimed` retry,
    // let `red_ci` inspect workflow attempts so a confirmed newer attempt promotes `claimed` to
    // `pending` and clears `check_failed` on the rerun webhook without waiting for a tick.
    let retry_pull = super::retry::Pull { project, number };
    let was_claimed = super::retry::read(retry_pull, &head)
        .await?
        .is_some_and(|row| row.state == super::retry::State::Claimed);
    if !was_claimed {
        return Ok(false);
    }
    let was_asked = super::route::asked(&crate::tasks::find(task).await?);
    let ci = match Ci::read(&repository, &pull.base.name, head.clone()).await {
        Err(unread) if unread.code == orbit::UNREAD => {
            return Box::pin(policy_unread(
                host,
                reviews,
                &repository,
                task,
                &pull,
                unread,
            ))
            .await;
        }
        ci => ci?,
    };
    let _ = Box::pin(red_ci(
        &repository,
        &pull,
        task,
        &recorded,
        &ci,
        Veto::Later,
    ))
    .await?;
    let still_claimed = super::retry::read(retry_pull, &head)
        .await?
        .is_some_and(|row| row.state == super::retry::State::Claimed);
    let still_asked = super::route::asked(&crate::tasks::find(task).await?);
    Ok(!still_claimed || (was_asked && !still_asked))
}

/// Published tasks in `project` whose published head or open evicted merge group matches `head`,
/// filtered to `pulls` when the delivery names pull requests.
async fn concerned_for_checks(
    reviews: &dyn TaskReviews,
    project: i64,
    head: &Commit,
    pulls: &[u64],
) -> HostResult<Vec<(i64, u64)>> {
    let mut published: Vec<(i64, u64)> = reviews
        .published_tasks(project, TaskPublicationMatch::Commit(head.clone()))
        .await?
        .into_iter()
        .filter(|(_, number)| pulls.is_empty() || pulls.contains(number))
        .collect();
    for number in state::pulls_for_evicted_group(project, head).await? {
        if !pulls.is_empty() && !pulls.contains(&number) {
            continue;
        }
        for pair in reviews
            .published_tasks(project, TaskPublicationMatch::Number(number))
            .await?
        {
            if !published.contains(&pair) {
                published.push(pair);
            }
        }
    }
    Ok(published)
}

/// The task publications a delivery concerns, and the pull requests it names that no task published.
async fn concerned(
    host: &dyn Host,
    reviews: &dyn TaskReviews,
    project: i64,
    event: &MergeEvent,
) -> HostResult<(Vec<(i64, u64)>, Vec<u64>)> {
    Ok(match event {
        MergeEvent::Checks {
            head,
            pulls,
            failed,
            ..
        } => {
            let published = concerned_for_checks(reviews, project, head, pulls).await?;
            let mut numbers = pulls.clone();
            // A commit status names no pull request: a red one concerns every open pull request at its head, so its
            // failure is kept however quickly a rerun turns it green.
            if pulls.is_empty() && failed.is_some() && auto_merge(host, project).await? {
                numbers = open_at(host, project, head).await?;
            }
            let mut standalone = Vec::new();
            for number in numbers {
                if !published.iter().any(|&(_, published)| published == number)
                    && unpublished(reviews, project, number).await?
                {
                    standalone.push(number);
                }
            }
            (published, standalone)
        }
        MergeEvent::ChecksRunning { head, pulls } => (
            concerned_for_checks(reviews, project, head, pulls).await?,
            Vec::new(),
        ),
        MergeEvent::PullRequest { number, .. }
        | MergeEvent::Enqueued { number }
        | MergeEvent::Merged { number, .. }
        | MergeEvent::MergeGroup { number, .. }
        | MergeEvent::Dequeued { number, .. }
        | MergeEvent::MergeGroupDestroyed { number, .. } => {
            let published = reviews
                .published_tasks(project, TaskPublicationMatch::Number(*number))
                .await?;
            let standalone = if published.is_empty() {
                vec![*number]
            } else {
                Vec::new()
            };
            (published, standalone)
        }
        MergeEvent::Push { branch, .. } => {
            // GitHub sends no pull request event when the target branch moves: a push to the Project's default branch
            // concerns every task publication of the Project, for a conflict and for its admission.
            if default_branch(host, project).await?.as_deref() != Some(branch.as_str()) {
                return Ok((Vec::new(), Vec::new()));
            }
            // A moved `main` also decides again about a pull request without a task that a merge conflict evicted.
            let mut standalone = Vec::new();
            if orbit::names(host, project).await? {
                for number in eviction::pulls(project).await? {
                    if unpublished(reviews, project, number).await? {
                        standalone.push(number);
                    }
                }
            }
            (
                reviews
                    .published_tasks(project, TaskPublicationMatch::Any)
                    .await?,
                standalone,
            )
        }
        _ => (Vec::new(), Vec::new()),
    })
}

/// The Project's open pull requests whose head is `head`.
async fn open_at(host: &dyn Host, project: i64, head: &Commit) -> HostResult<Vec<u64>> {
    let repository = match connected_repository(host, project).await {
        Err(refusal) if IDLE.contains(&refusal.code) => return Ok(Vec::new()),
        repository => repository?,
    };
    Ok(repository
        .github
        .list_open_pulls()
        .await
        .map_err(github_error)?
        .into_iter()
        .filter(|pull| pull.head.sha == head.as_str())
        .map(|pull| pull.number)
        .collect())
}

/// Short leaf lock serializing `task_pull_state` writes with live PR/queue-membership reads.
/// Never held across slow CI, log or attribution reads, and always acquired inside any task or
/// standalone PR lock.
pub(super) fn state_lock(project: i64, number: u64) -> String {
    format!("pr-state:{project}:{number}")
}

/// Identifies the exact queue cycle and optional destroyed merge group an eviction pass is acting on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct EvictionCycle {
    pub cycle: i64,
    pub group: Option<Commit>,
}

/// Handles a `pull_request.enqueued` webhook by checking live exact-head queue membership for
/// held pull requests only. Never triggers admission, so a delayed `enqueued` delivery arriving
/// after a manual dequeue before its `dequeued` webhook cannot auto-re-enqueue the pull request.
async fn observe_enqueued(
    host: &Arc<dyn Host>,
    reviews: &Arc<dyn TaskReviews>,
    project: i64,
    published: &[(i64, u64)],
    standalone: &[u64],
) -> HostResult<()> {
    if published.is_empty() && standalone.is_empty() {
        return Ok(());
    }
    let repository = match connected_repository(&**host, project).await {
        Err(refusal) if IDLE.contains(&refusal.code) => return Ok(()),
        repository => repository?,
    };
    let mut numbers: BTreeSet<u64> = published.iter().map(|&(_, number)| number).collect();
    numbers.extend(standalone.iter().copied());
    for number in numbers {
        let observed = {
            let _lock = host.lock(TASKS, &state_lock(project, number)).await?;
            let pull = match repository.pull_any(number).await {
                Err(refusal)
                    if refusal.code == outside_task().code || RECORDED.contains(&refusal.code) =>
                {
                    continue;
                }
                pull => pull?,
            };
            if pull.merged || pull.state != "open" || pull.draft {
                continue;
            }
            let head = commit(&pull.head.sha)?;
            let recorded = state::observe(project, number, &head).await?;
            if recorded.hold(&head).is_none() {
                continue;
            }
            match reentered(&repository, &pull, &head).await {
                Ok(true) => (pull, head),
                Ok(false) => continue,
                Err(refusal) if RECORDED.contains(&refusal.code) => continue,
                Err(refusal) => return Err(refusal),
            }
        };
        let (pull, head) = observed;
        for &(task, pr) in published {
            if pr != number {
                continue;
            }
            clear_merge_refusal_state(&**reviews, task).await?;
            if reviews
                .admission_refusal(task)
                .await?
                .as_deref()
                .is_some_and(|code| {
                    matches!(
                        code,
                        "tasks.pr_merge.manually_dequeued"
                            | "tasks.pr_merge.failed_check"
                            | "tasks.pr_merge.dequeue_pending"
                            | super::repairs::MAIN_RED
                    )
                })
            {
                reviews.set_admission_refusal(task, None).await?;
            }
            let target = super::route::Target {
                eviction: false,
                task,
                number,
                head: &head,
                repository: &repository,
            };
            match Box::pin(super::route::refresh(
                &**host,
                target,
                &pull.base.name,
                None,
                super::route::RefreshTrigger::Reconcile,
            ))
            .await
            {
                Err(unread) if unread.code == orbit::UNREAD => {}
                refreshed => {
                    refreshed?;
                }
            }
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecordOutcome {
    Continue,
    GroupAccepted,
    GroupRejected,
}

/// Records what the delivery itself says and GitHub shows nowhere else, before anything reads GitHub: an active merge
/// group, a dequeue, a destroyed merge group, and a reopening, which ends a manual dequeue's hold.
async fn record(
    host: &dyn Host,
    reviews: &dyn TaskReviews,
    project: i64,
    event: &MergeEvent,
    published: &[(i64, u64)],
    standalone: &[u64],
) -> HostResult<RecordOutcome> {
    // Serialize state writes with the live membership read, never with slow CI or attribution.
    let lock = match event {
        MergeEvent::MergeGroup { number, .. }
        | MergeEvent::Dequeued { number, .. }
        | MergeEvent::MergeGroupDestroyed { number, .. }
        | MergeEvent::PullRequest {
            number,
            reopened: true,
            ..
        } => Some(host.lock(TASKS, &state_lock(project, *number)).await?),
        _ => None,
    };
    let numbers = || {
        published
            .iter()
            .map(|&(_, number)| number)
            .chain(standalone.iter().copied())
    };
    match event {
        MergeEvent::PullRequest {
            number,
            reopened: true,
            ..
        } if numbers().next().is_some() => {
            state::release_dequeue(project, *number).await?;
            drop(lock);
            for &(task, pr) in published {
                if pr == *number {
                    clear_merge_refusal_state(reviews, task).await?;
                }
            }
        }
        MergeEvent::MergeGroup {
            number,
            group: Some(group),
            group_at,
        } if numbers().next().is_some() => {
            state::record_active_group(project, *number, group, *group_at).await?;
        }
        MergeEvent::Dequeued {
            number,
            head,
            reason,
        } if numbers().next().is_some() => {
            state::record_dequeue(project, *number, head, reason.as_deref()).await?;
            if orbit::names(host, project).await? {
                eviction::dequeued(project, *number, head, reason.as_deref()).await?;
            }
        }
        MergeEvent::MergeGroupDestroyed {
            number,
            group,
            group_at,
            reason,
        } if numbers().next().is_some() && reason.as_deref() != Some("merged") => {
            if let Some(group) = group
                && orbit::names(host, project).await?
            {
                eviction::group(project, *number, group).await?;
            }
            // The group's head is synthetic: the pull request's own head is read live.
            let repository = match connected_repository(host, project).await {
                Err(refusal) if IDLE.contains(&refusal.code) => return Ok(RecordOutcome::Continue),
                repository => repository?,
            };
            let pull = match repository.pull_any(*number).await {
                Err(refusal) if refusal.code == outside_task().code => {
                    return Ok(RecordOutcome::Continue);
                }
                pull => pull?,
            };
            if pull.state == "open" && !pull.merged {
                let head = commit(&pull.head.sha)?;
                let accepted = state::record_group(
                    project,
                    *number,
                    &head,
                    group.as_ref(),
                    *group_at,
                    reason.as_deref(),
                )
                .await?;
                return Ok(if accepted {
                    RecordOutcome::GroupAccepted
                } else {
                    RecordOutcome::GroupRejected
                });
            }
        }
        _ => {}
    }
    Ok(RecordOutcome::Continue)
}

pub(super) async fn task_published(task: i64) -> HostResult<()> {
    let (host, reviews) = resolve_services().await?;
    let Some(target) = reviews.merge_target(task).await? else {
        return Ok(());
    };
    let Some(TaskPullRequest { number, .. }) = target.pull_request else {
        return Ok(());
    };
    reconcile_pull(&host, &reviews, target.project, Some(task), number, None)
        .await
        .map(drop)
}

/// The periodic tick: every open task publication, and with `auto_merge` every open pull request of the Project, is
/// reconciled as if its webhook had just arrived. A failed read skips that Project or pull request until the next tick;
/// it never reads as no pull requests.
pub(crate) async fn reconcile_tick() -> HostResult<()> {
    let (host, reviews) = resolve_services().await?;
    if !conflicts_enabled(&*host).await? {
        return Ok(());
    }
    // A tick still running (a task lock it waits on) makes the next one skip.
    let Ok(_tick) = host.try_lock(TASKS, "pulls:reconcile") else {
        return Ok(());
    };
    let mut projects: BTreeSet<i64> = auto_merge_projects(&*host).await?.into_iter().collect();
    projects.extend(reviews.published_projects().await?);
    projects.extend(crate::merged::completed_unmerged_blocker_projects().await?);
    for project in projects {
        if let Err(error) = reconcile_project(&host, &reviews, project).await {
            tracing::warn!(
                project,
                code = error.code,
                "Could not reconcile the Project's pull requests"
            );
        }
    }
    Ok(())
}

/// Reconciles every pull request of Project `project` in the background, as the tick would: a shared repair ended, so
/// the task pull requests that waited for it need not wait for the next tick.
pub(crate) fn reconcile_project_soon(project: i64) {
    laravel::task::spawn(async move {
        let reconciled = async {
            let (host, reviews) = resolve_services().await?;
            if !conflicts_enabled(&*host).await? {
                return Ok(());
            }
            // One pass waiting behind a running one covers every repair that ends meanwhile.
            let Ok(waiting) = host.try_lock(TASKS, &format!("pulls:reconcile-soon:{project}"))
            else {
                return Ok(());
            };
            reconcile_project_after(&host, &reviews, project, Some(waiting)).await
        };
        if let Err(error) = reconciled.await {
            tracing::warn!(
                project,
                code = error.code,
                "Could not reconcile the Project's pull requests after a shared repair ended"
            );
        }
    });
}

async fn reconcile_project(
    host: &Arc<dyn Host>,
    reviews: &Arc<dyn TaskReviews>,
    project: i64,
) -> HostResult<()> {
    reconcile_project_after(host, reviews, project, None).await
}

/// [`reconcile_project`] once no other pass of the Project runs, letting go of `waiting` as it starts. Every pull request
/// shares one connection, so the App's token and bot account are read once per pass.
async fn reconcile_project_after(
    host: &Arc<dyn Host>,
    reviews: &Arc<dyn TaskReviews>,
    project: i64,
    waiting: Option<HostLock>,
) -> HostResult<()> {
    let _running = host
        .lock(TASKS, &format!("pulls:reconcile:{project}"))
        .await?;
    drop(waiting);
    let published = reviews
        .published_tasks(project, TaskPublicationMatch::Any)
        .await?;
    let blocked_merges = crate::merged::completed_unmerged_blockers(project).await?;
    let auto_merge_on = auto_merge(&**host, project).await?;
    if published.is_empty() && blocked_merges.is_empty() && !auto_merge_on {
        return Ok(());
    }
    let repository = match connected_repository(&**host, project).await {
        Err(refusal) if IDLE.contains(&refusal.code) => return Ok(()),
        repository => repository?,
    };
    for &(task, number) in &published {
        let reconciled = Box::pin(reconcile_task(
            host,
            reviews,
            &repository,
            task,
            number,
            None,
            Veto::Now,
        ))
        .await;
        if let Err(error) = reconciled {
            tracing::warn!(
                project,
                task,
                pr = number,
                code = error.code,
                "Could not reconcile the task's pull request"
            );
        }
    }
    for &(task, number) in &blocked_merges {
        match repository.pull_any(number).await {
            Ok(pull) if pull.merged => {
                if let Err(error) = merged(&**host, project, &pull).await {
                    tracing::warn!(
                        project,
                        task,
                        pr = number,
                        code = error.code,
                        "Could not record merge of completed blocker pull request"
                    );
                }
            }
            Ok(_) => {}
            Err(error) => {
                tracing::warn!(
                    project,
                    task,
                    pr = number,
                    code = error.code,
                    "Could not read completed blocker pull request"
                );
            }
        }
    }
    if !auto_merge_on {
        return Ok(());
    }
    let pulls = repository
        .github
        .list_open_pulls()
        .await
        .map_err(github_error)?;
    // Only authors whose pull requests may be admitted cost further reads.
    for pull in pulls.iter().filter(|pull| {
        !published.iter().any(|&(_, number)| number == pull.number)
            && ((pull.user.kind == "User" && pull.user.id == TRUSTED_AUTHOR_ID)
                || repository.looks_like_app(pull))
    }) {
        if let Err(error) =
            reconcile_standalone(host, reviews, &repository, pull.number, None).await
        {
            tracing::warn!(
                project,
                pr = pull.number,
                code = error.code,
                "Could not reconcile the pull request"
            );
        }
    }
    Ok(())
}

/// Reconciles pull request `number` of Project `project` with what GitHub shows now. `task` is the top-level task that
/// published it, or `None` for a pull request no task published. Idempotent: a duplicate webhook or a tick that finds
/// nothing new changes nothing. Answers whether it started something: a queue admission, a direct merge, a conflict or
/// a red CI round. `named` is a red check a delivery named on a commit: it is recorded only when that commit is the
/// live head.
pub(super) async fn reconcile_pull(
    host: &Arc<dyn Host>,
    reviews: &Arc<dyn TaskReviews>,
    project: i64,
    task: Option<i64>,
    number: u64,
    named: Option<(&Commit, &FailedCheck)>,
) -> HostResult<bool> {
    reconcile_delivery(host, reviews, project, task, number, named, Veto::Now).await
}

/// [`reconcile_pull`] for a delivery, whose `veto` says whether a red CI eviction recorded without its merge group
/// starts the head's eviction round now.
async fn reconcile_delivery(
    host: &Arc<dyn Host>,
    reviews: &Arc<dyn TaskReviews>,
    project: i64,
    task: Option<i64>,
    number: u64,
    named: Option<(&Commit, &FailedCheck)>,
    veto: Veto,
) -> HostResult<bool> {
    // The local checks first: a pull request the reconciler has nothing to do with costs no GitHub access.
    let concerned = match task {
        Some(task) => {
            conflicts_enabled(&**host).await?
                && publication(&**reviews, project, task)
                    .await?
                    .map(|pr| pr.number)
                    == Some(number)
        }
        None => {
            enabled(&**host, project).await? && unpublished(&**reviews, project, number).await?
        }
    };
    if !concerned {
        return Ok(false);
    }
    let repository = match connected_repository(&**host, project).await {
        Err(refusal) if IDLE.contains(&refusal.code) => return Ok(false),
        repository => repository?,
    };
    match task {
        Some(task) => {
            Box::pin(reconcile_task(
                host,
                reviews,
                &repository,
                task,
                number,
                named,
                veto,
            ))
            .await
        }
        None => reconcile_standalone(host, reviews, &repository, number, named).await,
    }
}

/// Records the red check a delivery named on `head` once the live read confirmed `head` is the pull request's head. A
/// rerun does not move the head, so the failure is kept however quickly the rerun turns green; a late delivery for an
/// earlier head records nothing.
async fn record_named(
    project: i64,
    number: u64,
    head: &Commit,
    named: Option<(&Commit, &FailedCheck)>,
) -> HostResult<()> {
    match named {
        Some((commit, failed)) if commit == head => {
            state::record_failure(project, number, head, failed).await
        }
        _ => Ok(()),
    }
}

/// Records what a live read of `head`'s own checks shows: its first failure, or that a recorded one recovered. Checks
/// that still run decide nothing.
async fn record_ci(project: i64, number: u64, head: &Commit, ci: &Ci) -> HostResult<()> {
    if let Some(failed) = ci.failure() {
        state::record_failure(project, number, head, &failed).await
    } else if ci.green {
        state::record_recovery(project, number, head).await
    } else {
        Ok(())
    }
}

/// Brings the failure recorded on `head`, if any, up to date with a live read of its checks: green recovers it and red
/// ends that recovery. A read that decides something else never records a first failure here.
async fn settle_recorded(project: i64, number: u64, head: &Commit, ci: &Ci) -> HostResult<()> {
    if ci.failure().is_some() {
        state::end_recovery(project, number, head).await
    } else if ci.green {
        state::record_recovery(project, number, head).await
    } else {
        Ok(())
    }
}

/// Reads the checks of a head that no decision of this pass waits for, such as a draft under repair, while a failure is
/// recorded on it: a rerun can recover it, and another can fail again. A failed read changes nothing, and the next pass
/// reads them again.
async fn undecided_ci(
    repository: &Repository,
    number: u64,
    base: &str,
    head: &Commit,
) -> HostResult<()> {
    let project = repository.project;
    if !state::failure_recorded(project, number, head).await? {
        return Ok(());
    }
    match Ci::read(repository, base, head.clone()).await {
        Ok(ci) => settle_recorded(project, number, head, &ci).await,
        Err(error) => {
            tracing::warn!(
                number,
                code = error.code,
                "Could not read the checks of a head with a recorded failure"
            );
            Ok(())
        }
    }
}

/// Whether a reviewed draft becomes Ready without CI, with `auto_merge` on or off: its head never gets a check
/// ([`Ci::no_checks`]), so no delivery would ever end the wait. The task's `objectives` say whether it needs hosted CI,
/// which `needs_evidence` no longer tells once it was spent.
fn draft_no_checks_ready(
    draft: &crate::workflow::Draft,
    ci: &Ci,
    objectives: Option<&[TaskObjective]>,
) -> bool {
    !objectives.is_some_and(crate::objective::needs_hosted_ci)
        && !draft.needs_evidence
        && draft.reviewed
        && ci.no_checks()
}

/// Whether a managed draft is still the task's own publication.
enum Owned {
    Yes,
    /// Orbit leaves the draft alone. The hold says why, unless only GitHub's mergeability, not known yet, tells which.
    No(Option<HoldReason>),
}

/// Whether `pull`, published by `task` at `head`, is still the App's pull request from the task's branch to the default
/// branch at that head. Nothing Orbit does later changes a no.
async fn ownership(
    host: &Arc<dyn Host>,
    reviews: &dyn TaskReviews,
    repository: &Repository,
    task: i64,
    pull: &PullRequest,
    head: &Commit,
) -> HostResult<Owned> {
    let project = repository.project;
    // The same fact holds a conflicted draft for its conflict.
    let unless_conflicted =
        |conflicted, clean| pull.mergeable.map(|ok| if ok { clean } else { conflicted });
    if repository.author(pull).await? != Author::App {
        return Ok(Owned::No(Some(HoldReason::DraftAuthor)));
    }
    let branch = reviews.branch(&**host, task).await?;
    let default = default_branch(&**host, project).await?;
    if branch
        .as_ref()
        .is_some_and(|b| b.project != project || b.name != pull.head.name)
        || default.as_ref().is_some_and(|name| *name != pull.base.name)
    {
        return Ok(Owned::No(Some(HoldReason::DraftBranch)));
    }
    Ok(if branch.is_none() {
        Owned::No(unless_conflicted(
            HoldReason::ConflictInstance,
            HoldReason::DraftInstance,
        ))
    } else if default.is_none() {
        Owned::No(unless_conflicted(
            HoldReason::ConflictNoBase,
            HoldReason::DraftBranch,
        ))
    } else if pull.head.sha != head.as_str() {
        Owned::No(unless_conflicted(
            HoldReason::ConflictMoved,
            HoldReason::DraftMoved,
        ))
    } else {
        Owned::Yes
    })
}

/// The CI of draft `pull` at its published `head`, for a red CI read.
fn draft_red<'a>(
    repository: &'a Repository,
    task: i64,
    pull: &'a PullRequest,
    head: &'a Commit,
    ci: &'a Ci,
) -> RedCi<'a> {
    RedCi {
        task,
        number: pull.number,
        head,
        head_branch: &pull.head.name,
        base_branch: &pull.base.name,
        repository,
        repository_id: pull.base.repo.as_ref().map(|r| r.id),
        checked: Checked::Head,
        eviction: None,
        ci,
    }
}

/// Whether only settled CI may decide about `head` now: a person was asked, the task waits for an outage, the base branch
/// or a rerun, or a failure came back after its rerun. Decides only while the task lock is held.
async fn waits_for_settled_ci(
    reviews: &dyn TaskReviews,
    task: i64,
    pull: super::retry::Pull,
    head: &Commit,
) -> HostResult<bool> {
    Ok(crate::tasks::find(task).await?.hold().is_some()
        || matches!(
            reviews.admission_refusal(task).await?.as_deref(),
            Some(
                super::repairs::MAIN_RED
                    | super::red_ci::CI_INFRA_FAILURE
                    | super::retry::CI_RETRY
                    | super::retry::CI_REPEATED
            )
        )
        || super::retry::read(pull, head)
            .await?
            .is_some_and(|retry| retry.open())
        || super::retry::held(pull).await?.is_some())
}

/// The finished failures of `draft`'s CI, with a brief of those already proven to be the task's: a repair of them need not
/// wait for the checks that still run. Read without the task lock, so the brief counts only once
/// [`waits_for_settled_ci`] allows it under that lock. Asked here too, it saves the reads.
async fn proven_early(
    host: &dyn Host,
    reviews: &dyn TaskReviews,
    red: RedCi<'_>,
    pull: super::retry::Pull,
    draft: &crate::workflow::Draft,
) -> HostResult<Early> {
    // A head already known to be red only waits for its verdict.
    let known = !draft.reviewed && draft.ci == Some(CiOutcome::Red);
    if known || waits_for_settled_ci(reviews, red.task, pull, red.head).await? {
        return Ok(Early::default());
    }
    Ok(super::red_ci::early(host, &red).await)
}

/// Only publications explicitly tracked by the automated workflow may
/// change draft status. User drafts keep their existing admission behavior.
async fn candidate(
    host: &Arc<dyn Host>,
    reviews: &dyn TaskReviews,
    repository: &Repository,
    task: i64,
    pull: &PullRequest,
    draft: &crate::workflow::Draft,
) -> HostResult<Option<PullRequest>> {
    let project = repository.project;
    let head = &draft.head;
    if !crate::publish::already_published(task, head).await? {
        return Ok(None);
    }
    match ownership(host, reviews, repository, task, pull, head).await? {
        Owned::Yes => problem::settle(task, Decision::Ownership, None).await?,
        Owned::No(hold) => {
            if let Some(hold) = hold {
                problem::settle(task, hold.decision(), Some(hold)).await?;
            }
            undecided_ci(repository, pull.number, &pull.base.name, head).await?;
            return Ok(None);
        }
    }
    if pull.mergeable == Some(true) {
        crate::merge::clear_successor_conflict(task, head).await?;
    }
    // The review runs alongside CI. A reviewer may already be in Conn after an interrupted
    // dispatch. Reconcile that request ID so its receipt can settle.
    if !draft.reviewed && crate::workflow::dispatch_pending(task).await? {
        let _lock = host.lock(TASKS, &task.to_string()).await?;
        if crate::workflow::draft(task).await?.as_ref() == Some(draft)
            && !super::blocked(&crate::tasks::find(task).await?)
        {
            crate::workflow::dispatch_with_host(host, task).await?;
        }
    }
    // An approval of an objective that needs hosted CI, carried or not, counts only with verified jobs of this very head.
    let hosted = draft.needs_evidence || crate::workflow::carry::hosted_pending(task, head).await?;
    // GitHub may suppress all pull_request runs on a conflicted head.
    // Hand it to conflict_event for a second read under the task lock.
    if pull.mergeable == Some(false) {
        return Ok(Some(pull.clone()));
    }
    let rerun = super::retry::Pull {
        project,
        number: pull.number,
    };
    let live_ci = Ci::read(repository, &pull.base.name, head.clone()).await;
    if let Ok(ci) = &live_ci {
        orbit::policy_read(reviews, repository, task).await?;
        settle_recorded(project, pull.number, head, ci).await?;
    }
    let repository_id = pull.base.repo.as_ref().map(|repo| repo.id);
    // Whether GitHub's own checks are green on a rejected head. The findings go back whatever this says.
    let mut rejected_green = false;
    let (ci, early_red) = if draft.rejected() {
        // Findings go back whatever CI says, also when it cannot be read. Only a failure that is still there goes along.
        match live_ci {
            Ok(ci)
                if draft.ci == Some(CiOutcome::Red) && ci.settled() && ci.failure().is_some() =>
            {
                (Some(ci), Early::default())
            }
            Ok(ci) if ci.green => {
                rejected_green = !hosted
                    || super::verify_hosted(task, repository, repository_id, &ci)
                        .await
                        .is_ok();
                (None, Early::default())
            }
            Ok(ci) => {
                let red = draft_red(repository, task, pull, head, &ci);
                let early = Box::pin(proven_early(&**host, reviews, red, rerun, draft)).await?;
                (None, early)
            }
            Err(_) => (None, Early::default()),
        }
    } else {
        let ci = live_ci?;
        let objectives = crate::tasks::find(task).await?.objectives;
        let no_checks = !hosted && draft_no_checks_ready(draft, &ci, objectives.as_deref());
        if ci.settled() || no_checks {
            (Some(ci), Early::default())
        } else {
            let red = draft_red(repository, task, pull, head, &ci);
            let early = Box::pin(proven_early(&**host, reviews, red, rerun, draft)).await?;
            if early.brief.is_none() {
                return Ok(None);
            }
            (None, early)
        }
    };
    if ci.as_ref().is_some_and(|ci| ci.failure().is_none())
        && reviews.admission_refusal(task).await?.as_deref() == Some(super::repairs::MAIN_RED)
        && super::repairs::waiting(task, repository, &pull.base.name).await?
    {
        return Ok(None);
    }
    // Red CI must clear the infrastructure and shared-base holds before red_ci::checks verifies it.
    let mut evidence = None;
    if let Some(ci) = ci.as_ref().filter(|ci| hosted && ci.green) {
        match super::verify_hosted(task, repository, repository_id, ci).await {
            Ok(verified) => evidence = Some(verified),
            Err(refusal) if RECORDED.contains(&refusal.code) => {
                refuse(reviews, task, refusal.code).await?;
                return Ok(None);
            }
            Err(refusal) => return Err(refusal),
        }
    }
    let lock = host.lock(TASKS, &task.to_string()).await?;
    let Some(draft) = crate::workflow::draft(task)
        .await?
        .filter(|d| d.head == *head && !d.ready && !d.update_body)
    else {
        return Ok(None);
    };
    // Carried since the check above, or still without results: the next refresh verifies them first. Red CI goes on to
    // `red_ci::checks`, which verifies them after its holds.
    if ci.as_ref().is_none_or(|ci| ci.failure().is_none())
        && crate::workflow::carry::hosted_pending(task, head).await?
        && !draft.rejected()
    {
        return Ok(None);
    }
    let group = crate::tasks::find(task).await?;
    if super::blocked(&group)
        || group.merged_at.is_some()
        || group.ended_at.is_some()
        || (ci.as_ref().is_some_and(|ci| ci.green) && draft.needs_evidence && evidence.is_none())
    {
        return Ok(None);
    }
    let live = repository.pull(pull.number).await?;
    if live.state != "open"
        || live.merged
        || live.head != pull.head
        || live.base.name != pull.base.name
        || live.node_id != pull.node_id
    {
        return Ok(None);
    }
    // The base can move during the CI read. No red repair or green join
    // may consume this head once GitHub has confirmed a conflict.
    if live.mergeable == Some(false) {
        return Ok(Some(live));
    }
    // Green checks end the count of the CI repairs before them, also beside findings. A draft promoted without any check
    // proves nothing.
    if rejected_green || ci.as_ref().is_some_and(|ci| ci.green) {
        crate::feedback::recovered(task, head).await?;
    }
    // The early read ran without the lock: a hold or green CI recorded since leaves its failures to the settled read.
    let Early { first, brief } = early_red;
    let proven = if brief.is_some()
        && draft.ci != Some(CiOutcome::Green)
        && !waits_for_settled_ci(reviews, task, rerun, head).await?
    {
        brief
    } else {
        None
    };
    // Red CI joins a change request only when it was recorded before the verdict and is still red. Everything else sends
    // the findings back by themselves, which spends no CI repair.
    let still_red = proven.is_some() || ci.as_ref().is_some_and(|ci| ci.failure().is_some());
    if draft.rejected() && !(draft.ci == Some(CiOutcome::Red) && still_red) {
        if let Some(failed) = &first {
            state::record_first_ci(task, project, pull.number, head, FirstCi::Failed(failed))
                .await?;
        }
        if crate::tasks::transaction(crate::workflow::return_findings(
            task,
            head,
            proven.as_deref(),
        ))
        .await?
        {
            crate::workflow::dispatch_with_host(host, task).await?;
        }
        return Ok(None);
    }
    let Some(ci) = ci else {
        let Some(brief) = &proven else {
            return Ok(None);
        };
        if let Some(failed) = &first {
            state::record_failure(project, pull.number, head, failed).await?;
            state::record_first_ci(task, project, pull.number, head, FirstCi::Failed(failed))
                .await?;
        }
        crate::workflow::observe_ci(task, head, CiOutcome::Red, None).await?;
        // A reviewer still at work keeps its turn: the refresh after its verdict joins both. The round is recorded for
        // this head, so the rest of its checks start no second one.
        if crate::tasks::transaction(crate::workflow::join(task, head, Some(brief))).await? {
            crate::workflow::dispatch_with_host(host, task).await?;
        }
        return Ok(None);
    };
    // `group` was read under the lock, and so was that no carried approval waits for hosted results.
    let no_checks = draft_no_checks_ready(&draft, &ci, group.objectives.as_deref());
    if !ci.green && !no_checks {
        if let Some(failed) = ci.failure() {
            state::record_failure(project, pull.number, head, &failed).await?;
            state::record_first_ci(task, project, pull.number, head, FirstCi::Failed(&failed))
                .await?;
        }
        drop(lock);
        super::red_ci::checks(draft_red(repository, task, pull, head, &ci)).await?;
        return Ok(None);
    }
    crate::workflow::observe_ci(task, head, CiOutcome::Green, evidence.as_deref()).await?;
    if ci.green {
        state::record_first_ci(task, project, pull.number, head, FirstCi::Passed).await?;
        problem::settle(task, Decision::BaseRepair, None).await?;
    }
    if !draft.reviewed {
        return Ok(None);
    }
    if crate::tasks::transaction(crate::workflow::join(task, head, None)).await? {
        crate::workflow::dispatch_with_host(host, task).await?;
    }
    if !crate::workflow::draft(task)
        .await?
        .is_some_and(|d| d.head == *head && !d.ready)
        || crate::tasks::find(task).await?.hold().is_some()
        || !reviews.approved(task, head).await?
    {
        return Ok(None);
    }
    if live.mergeable != Some(true) {
        return Ok(None);
    }
    let gate = if no_checks {
        CiGate::AllowNoChecks
    } else {
        CiGate::Required
    };
    let eligible = eligible_with(reviews, task, repository, &live, Ok(Some(&ci)), gate).await;
    if let Err(refusal) = eligible {
        if RECORDED.contains(&refusal.code) {
            refuse(reviews, task, refusal.code).await?;
            return Ok(None);
        }
        return Err(refusal);
    }
    let ready = super::change_draft(repository, &live, super::DraftState::Ready).await?;
    crate::workflow::ready(task, head).await?;
    crate::publish::record_ready(task, chrono::Utc::now()).await?;
    Ok(Some(ready))
}

enum BotDraft {
    /// Promoted to Ready on GitHub with the verified CI already read for this head.
    Promoted(Box<(PullRequest, Ci)>),
    /// A recorded refusal kept the draft out; preserve it instead of overwriting with `not_ready`.
    Refused,
    /// Waiting on mergeability, approval, non-redraft hold, or unsettled checks.
    Pending,
}

/// Self-heals an unmanaged, App-authored draft pull request whose latest GitHub draft transition belongs to Orbit's
/// App bot (or was opened as a draft and never converted to draft by a person). Re-verifies approval, holds,
/// mergeability, CI eligibility, and bot draft origin under the task lock before marking Ready on GitHub.
async fn promote_bot_draft(
    host: &Arc<dyn Host>,
    reviews: &dyn TaskReviews,
    repository: &Repository,
    task: i64,
    pull: &PullRequest,
    head: &Commit,
) -> HostResult<BotDraft> {
    if pull.mergeable != Some(true) {
        return Ok(BotDraft::Pending);
    }
    let group = crate::tasks::find(task).await?;
    if group.ended_at.is_some()
        || group.merged_at.is_some()
        || super::blocked(&group)
        || crate::tasks::status_of(&group)? != crate::model::TaskStatus::WaitingForReview
        || crate::workflow::interactive_editing(task).await?
        || group.hold().is_some()
        || !reviews.approved(task, head).await?
        || !matches!(
            ownership(host, reviews, repository, task, pull, head).await?,
            Owned::Yes
        )
    {
        return Ok(BotDraft::Pending);
    }
    let ci = Ci::read(repository, &pull.base.name, head.clone()).await?;
    orbit::policy_read(reviews, repository, task).await?;
    if ci.failure().is_none()
        && reviews.admission_refusal(task).await?.as_deref() == Some(super::repairs::MAIN_RED)
        && super::repairs::waiting(task, repository, &pull.base.name).await?
    {
        return Ok(BotDraft::Refused);
    }
    let hosted = super::needs_hosted_ci(task).await?;
    let repository_id = pull.base.repo.as_ref().map(|repo| repo.id);
    if hosted
        && ci.green
        && let Err(refusal) = super::verify_hosted(task, repository, repository_id, &ci).await
    {
        if RECORDED.contains(&refusal.code) {
            refuse(reviews, task, refusal.code).await?;
            return Ok(BotDraft::Refused);
        }
        return Err(refusal);
    }
    if !ci.settled() && (hosted || !ci.no_checks()) {
        return Ok(BotDraft::Pending);
    }
    let _lock = host.lock(TASKS, &task.to_string()).await?;
    if crate::workflow::draft(task)
        .await?
        .is_some_and(|d| !d.ready)
    {
        return Ok(BotDraft::Pending);
    }
    let group = crate::tasks::find(task).await?;
    if group.ended_at.is_some()
        || group.merged_at.is_some()
        || super::blocked(&group)
        || crate::tasks::status_of(&group)? != crate::model::TaskStatus::WaitingForReview
        || crate::workflow::interactive_editing(task).await?
        || group.hold().is_some()
        || !reviews.approved(task, head).await?
    {
        return Ok(BotDraft::Pending);
    }
    let live = repository.pull(pull.number).await?;
    if live.state != "open"
        || live.merged
        || !live.draft
        || live.head != pull.head
        || live.base.name != pull.base.name
        || live.node_id != pull.node_id
        || live.mergeable != Some(true)
        || !matches!(
            ownership(host, reviews, repository, task, &live, head).await?,
            Owned::Yes
        )
        || !repository.bot_owned_draft(&live).await?
    {
        return Ok(BotDraft::Pending);
    }
    let gate = if orbit::protects(&**host, repository).await? {
        match orbit::target(&**host, repository, &live).await {
            Ok(()) => CiGate::Orbit,
            Err(refusal) if RECORDED.contains(&refusal.code) => {
                refuse(reviews, task, refusal.code).await?;
                return Ok(BotDraft::Refused);
            }
            Err(refusal) => return Err(refusal),
        }
    } else if hosted {
        CiGate::Required
    } else {
        CiGate::AllowNoChecks
    };
    if let Err(refusal) = eligible_with(reviews, task, repository, &live, Ok(Some(&ci)), gate).await
    {
        if RECORDED.contains(&refusal.code) {
            refuse(reviews, task, refusal.code).await?;
            return Ok(BotDraft::Refused);
        }
        return Err(refusal);
    }
    let ready = super::change_draft(repository, &live, super::DraftState::Ready).await?;
    crate::workflow::mark_ready_if_present(task, head).await?;
    crate::publish::record_ready(task, chrono::Utc::now()).await?;
    Ok(BotDraft::Promoted(Box::new((ready, ci))))
}

/// Carries the task's approval and publication to `head`, which someone pushed to the task's own pull request, once the
/// Hub proved from Git objects that it only updates the published head from the target branch. The proof runs without the
/// task lock; everything it rests on is checked again with it.
async fn carry_approval(
    host: &Arc<dyn Host>,
    reviews: &dyn TaskReviews,
    repository: &Repository,
    task: i64,
    pull: &PullRequest,
    head: &Commit,
) -> HostResult<Option<PullRequest>> {
    use crate::workflow::{PullDraftState, carry};
    let draft_state = |draft| {
        if draft {
            PullDraftState::Draft
        } else {
            PullDraftState::Ready
        }
    };
    let Some(plan) =
        carry::pushed(&**host, task, pull.number, head, draft_state(pull.draft)).await?
    else {
        return Ok(None);
    };
    if !matches!(
        ownership(host, reviews, repository, task, pull, head).await?,
        Owned::Yes
    ) {
        return Ok(None);
    }
    let Some(verdict) = carry::prove(&**host, task, &plan).await else {
        return Ok(None);
    };
    let lock = host.lock(TASKS, &task.to_string()).await?;
    let live = repository.pull(pull.number).await?;
    if live.state != "open"
        || live.merged
        || live.head != pull.head
        || live.base.name != pull.base.name
        || live.node_id != pull.node_id
        || !matches!(
            ownership(host, reviews, repository, task, &live, head).await?,
            Owned::Yes
        )
    {
        return Ok(None);
    }
    let settled =
        carry::settle_pushed(host, task, &plan, &verdict, draft_state(live.draft)).await?;
    if settled
        .as_ref()
        .is_some_and(|settled| settled.cleared_red_ci)
    {
        problem::settle(task, Decision::BaseRepair, None).await?;
        problem::settle(task, Decision::Redraft, None).await?;
        // Feedback that waited behind the red-CI round: its turn goes out, or a manual task wakes at its new gate.
        crate::workflow::dispatch_with_host(host, task).await?;
    }
    drop(lock);
    let Some(settled) = settled else {
        return Ok(None);
    };
    crate::publish::announce(
        task,
        &orbit_extension::PublishedPullRequest {
            pull_request: settled.pull_request,
            repository_id: live
                .base
                .repo
                .as_ref()
                .and_then(|repo| i64::try_from(repo.id).ok()),
        },
    )
    .await;
    if settled.waits_on_pull_request {
        crate::park::schedule(task).await;
    }
    Ok(Some(live))
}

/// Ends the count of each merge queue repair whose red checks have a newer green attempt on the same merge group. The
/// head's dequeue hold is independent of this accounting. A repair whose group cannot be read
/// counts on, and the next pass reads it again.
async fn evictions_recovered(repository: &Repository, task: i64, base: &str) -> HostResult<()> {
    for (source, eviction) in crate::feedback::counted_evictions(task).await? {
        // Without a red check to look for, the repair counts on.
        let Some(group) = eviction.group else {
            continue;
        };
        match Ci::read(repository, base, group).await {
            Ok(ci) if ci.repairs(&eviction.checks) => {
                crate::feedback::eviction_recovered(task, &source).await?;
            }
            Ok(_) => {}
            Err(error) => tracing::warn!(
                task,
                code = error.code,
                "Could not read the checks of an evicted merge group"
            ),
        }
    }
    Ok(())
}

/// A delivery can be older than the last dequeue. Only GitHub's live membership at
/// this exact head can start a new queue cycle. Called under the pull request lock.
async fn reentered(repository: &Repository, pull: &PullRequest, head: &Commit) -> HostResult<bool> {
    let project = repository.project;
    if is_orbit(&repository.name) {
        let live = orbit::main_queue(repository, pull, head).await?;
        if !live.queued {
            // Record removals seen while this held head is live so a later head never inherits them.
            eviction::observe(project, pull.number, head, &live).await?;
            return Ok(false);
        }
        // Advance the queue timeline mark before forgetting the old removal.
        eviction::read(project, pull.number, head, &live).await?;
    } else if queue_state(repository, pull, head).await? != QueueState::Queued {
        return Ok(false);
    }
    state::release_dequeue(project, pull.number).await?;
    Ok(true)
}

async fn observe(
    repository: &Repository,
    pull: &PullRequest,
    head: &Commit,
) -> HostResult<state::PullState> {
    let recorded = state::observe(repository.project, pull.number, head).await?;
    if !pull.draft && recorded.hold(head).is_some() && reentered(repository, pull, head).await? {
        return Ok(state::PullState::default());
    }
    Ok(recorded)
}

/// Revalidate after reading group checks, logs or attribution, under the task lock.
/// Returns the held PR-state leaf lock when `eviction` is still active so the caller can complete
/// its local state writes atomically against concurrent re-entry or dequeue events.
/// Eviction handling never withdraws a queue entry, even if it appears just after this read.
pub(super) async fn lock_current_eviction(
    host: &dyn Host,
    repository: &Repository,
    number: u64,
    head: &Commit,
    eviction: &EvictionCycle,
) -> HostResult<Option<HostLock>> {
    let project = repository.project;
    let lock = host.lock(TASKS, &state_lock(project, number)).await?;
    let recorded = state::read(project, number).await?;
    if recorded.queue_cycle != eviction.cycle
        || !recorded.evicted_for_ci(head)
        || recorded.evicted_group(head) != eviction.group.as_ref().map(Commit::as_str)
    {
        return Ok(None);
    }
    let pull = repository.pull(number).await?;
    if pull.state == "open"
        && !pull.merged
        && !pull.draft
        && pull.head.sha == head.as_str()
        && !reentered(repository, &pull, head).await?
    {
        Ok(Some(lock))
    } else {
        Ok(None)
    }
}

async fn reconcile_task(
    host: &Arc<dyn Host>,
    reviews: &Arc<dyn TaskReviews>,
    repository: &Repository,
    task: i64,
    number: u64,
    named: Option<(&Commit, &FailedCheck)>,
    veto: Veto,
) -> HostResult<bool> {
    let project = repository.project;
    if !conflicts_enabled(&**host).await?
        || publication(&**reviews, project, task)
            .await?
            .map(|pr| pr.number)
            != Some(number)
    {
        return Ok(false);
    }
    let (pull, head, recorded) = {
        let state_guard = host.lock(TASKS, &state_lock(project, number)).await?;
        let pull = match repository.pull_any(number).await {
            Err(refusal) if RECORDED.contains(&refusal.code) => {
                drop(state_guard);
                refuse(&**reviews, task, refusal.code).await?;
                return Ok(false);
            }
            pull => pull?,
        };
        if pull.merged {
            drop(state_guard);
            merged(&**host, project, &pull).await?;
            // A merge may let the next task of a dependency group into the queue.
            return admit_task(host, reviews, repository, task, pull, Ok(None)).await;
        }
        // A pull request closed unmerged keeps what was recorded for its head; only reopening it ends a dequeue's hold.
        if pull.state != "open" {
            state::closed(project, number).await?;
            drop(state_guard);
            // Closed without a merge, whatever closed it: the task that published it is cancelled unless it reopens first.
            crate::merged::closed_unmerged(project, number).await?;
            return Ok(false);
        }
        let head = commit(&pull.head.sha)?;
        let recorded = observe(repository, &pull, &head).await?;
        (pull, head, recorded)
    };
    problem::observe_head(task, &head).await?;
    let auto_merge_on = auto_merge(&**host, project).await?;
    if !auto_merge_on
        && !pull.draft
        && crate::workflow::draft(task)
            .await?
            .is_none_or(|draft| draft.ready)
        && crate::merged::can_auto_complete_ready(task).await?
    {
        crate::publish::record_ready_if_missing(task, chrono::Utc::now()).await?;
        reviews.set_admission_refusal(task, None).await?;
        return crate::merged::schedule_ready_if_open(task).await;
    }
    if !recorded.holds_merge_refusal(&head) {
        clear_merge_refusal_state(&**reviews, task).await?;
    }
    record_named(project, number, &head, named).await?;
    // A failure the delivery named on the live head is recorded, though a rerun may already show it green. On a ready
    // pull request it is also the task's first CI result unless one was kept before; a draft's CI is not.
    if let Some((commit, failed)) = named
        && *commit == head
        && !pull.draft
    {
        state::record_first_ci(task, project, number, &head, FirstCi::Failed(failed)).await?;
    }

    evictions_recovered(repository, task, &pull.base.name).await?;

    // GitHub shows another head than the published one. An approval that a clean update of its own pull request leaves
    // standing moves with it; for anything else the checks below keep the head out.
    let mut pull = pull;
    if let Some(live) = Box::pin(carry_approval(
        host, &**reviews, repository, task, &pull, &head,
    ))
    .await?
    {
        pull = live;
    }

    let target = super::route::Target {
        eviction: false,
        task,
        number,
        head: &head,
        repository,
    };
    // A change request goes back whatever CI shows. This refresh fails when CI cannot be read, so for a rejected draft it
    // comes after that decision.
    let rejected = crate::workflow::draft(task)
        .await?
        .is_some_and(|draft| !draft.ready && draft.rejected());
    let eviction = recorded
        .evicted_group(&head)
        .map(commit)
        .transpose()?
        .map(|group| EvictionCycle {
            cycle: recorded.queue_cycle,
            group: Some(group),
        });
    if !rejected {
        let refreshed = Box::pin(super::route::refresh(
            &**host,
            target,
            &pull.base.name,
            eviction.as_ref(),
            super::route::RefreshTrigger::Reconcile,
        ))
        .await;
        match refreshed {
            Err(unread) if unread.code == orbit::UNREAD => {
                return Box::pin(policy_unread(
                    host, reviews, repository, task, &pull, unread,
                ))
                .await;
            }
            refreshed => {
                refreshed?;
            }
        }
    }

    let mut red_ci_recovery = crate::workflow::red_ci_recovery(task).await?;
    let mut ci_read = false;
    if let Some(recovery) = red_ci_recovery.as_ref().filter(|r| {
        r.head == head
            && r.recoverable
            && (!pull.draft || r.allows_draft)
            && pull.mergeable != Some(false)
            && !recorded.evicted_for_ci(&head)
    }) {
        let ci = match Ci::read(repository, &pull.base.name, head.clone()).await {
            Err(unread) if unread.code == orbit::UNREAD => {
                return Box::pin(policy_unread(
                    host, reviews, repository, task, &pull, unread,
                ))
                .await;
            }
            ci => ci?,
        };
        settle_recorded(project, number, &head, &ci).await?;
        ci_read = true;
        // No reviewer saw the results of a head that needs hosted CI, so its rerun must be verified first.
        let hosted = super::needs_hosted_ci(task).await?;
        let verified = ci.settled()
            && ci.green
            && (!hosted
                || super::verify_hosted(
                    task,
                    repository,
                    pull.base.repo.as_ref().map(|repo| repo.id),
                    &ci,
                )
                .await
                .is_ok());
        if verified {
            let lock = host.lock(TASKS, &task.to_string()).await?;
            let live = repository.pull(pull.number).await?;
            if live.state == "open"
                && !live.merged
                && live.head == pull.head
                && live.base.name == pull.base.name
                && live.node_id == pull.node_id
                && live.mergeable != Some(false)
                && (!live.draft || recovery.allows_draft)
                && matches!(
                    ownership(host, &**reviews, repository, task, &live, &head).await?,
                    Owned::Yes
                )
                && crate::tasks::transaction(crate::workflow::recover_green_rerun(
                    task,
                    &head,
                    if live.draft {
                        crate::workflow::PullDraftState::Draft
                    } else {
                        crate::workflow::PullDraftState::Ready
                    },
                ))
                .await?
            {
                problem::settle(task, Decision::BaseRepair, None).await?;
                problem::settle(task, Decision::Redraft, None).await?;
                // Feedback that waited meanwhile: its turn goes out, or the gate a manual task pauses at wakes it.
                crate::workflow::dispatch_with_host(host, task).await?;
                pull = live;
                red_ci_recovery = None;
            }
            drop(lock);
        }
    }

    let managed = crate::workflow::draft(task).await?.filter(|d| !d.ready);
    let pull = if let Some(draft) = managed.as_ref() {
        // The draft can wait for its checks before the conflict is looked at below.
        if pull.mergeable == Some(true) {
            problem::settle(task, Decision::Conflict, None).await?;
        }
        let promoted =
            match Box::pin(candidate(host, &**reviews, repository, task, &pull, draft)).await {
                Err(unread) if unread.code == orbit::UNREAD => {
                    return Box::pin(policy_unread(
                        host, reviews, repository, task, &pull, unread,
                    ))
                    .await;
                }
                promoted => promoted?,
            };
        let Some(candidate) = promoted else {
            if rejected {
                Box::pin(super::route::refresh(
                    &**host,
                    target,
                    &pull.base.name,
                    eviction.as_ref(),
                    super::route::RefreshTrigger::Reconcile,
                ))
                .await?;
            }
            return Ok(false);
        };
        candidate
    } else {
        pull
    };
    if !auto_merge_on && !pull.draft && crate::merged::can_auto_complete_ready(task).await? {
        reviews.set_admission_refusal(task, None).await?;
        return crate::merged::schedule_ready_if_open(task).await;
    }
    // A confirmed conflict comes first, with or without `auto_merge`, and needs no CI read: a task under repair is
    // never admitted, and its repaired head clears what was recorded for this one. Tasks reads GitHub again only for the
    // conflict this read shows.
    // A person turned the ready pull request back into a draft: no round starts, so only a running one is asked for.
    let red_ci_draft = pull.draft
        && red_ci_recovery
            .as_ref()
            .is_some_and(|r| r.head == head && r.allows_draft);
    let bot_draft = if managed.is_none() && pull.draft && !red_ci_draft {
        repository.bot_owned_draft(&pull).await?
    } else {
        false
    };
    let redrafted = managed.is_none() && pull.draft && !red_ci_draft && !bot_draft;
    let mergeable = pull.mergeable.filter(|_| !redrafted);
    let conflict = reviews
        .conflict_event(Arc::clone(host), task, number, mergeable)
        .await;
    // Neither a draft nor a head in a conflict round gets as far as the CI read below, whether or not it conflicts again.
    // A managed draft either had its checks read as a candidate or hands its confirmed conflict off without CI.
    if !ci_read
        && managed.is_none()
        && ((pull.draft && !bot_draft) || !matches!(conflict, Ok(ConflictCheck::None)))
    {
        undecided_ci(repository, number, &pull.base.name, &head).await?;
    }
    if let check @ (ConflictCheck::Started | ConflictCheck::Repairing) = conflict? {
        if mergeable == Some(false) {
            crate::merge::record_conflict(task, &head).await?;
        }
        return Ok(check == ConflictCheck::Started);
    }

    // Their choice replaces every hold and says that nothing the pull request waits for is a problem.
    problem::settle(
        task,
        Decision::Redraft,
        redrafted.then_some(HoldReason::Redrafted),
    )
    .await?;

    if managed.is_some() && pull.mergeable == Some(false) {
        // A refusal (including an in-flight reviewer) leaves this draft alone.
        return Ok(false);
    }

    let (pull, promoted_ci) = if bot_draft {
        match Box::pin(promote_bot_draft(
            host, &**reviews, repository, task, &pull, &head,
        ))
        .await
        {
            Err(unread) if unread.code == orbit::UNREAD => {
                return Box::pin(policy_unread(
                    host, reviews, repository, task, &pull, unread,
                ))
                .await;
            }
            Ok(BotDraft::Promoted(promoted)) => {
                let (ready, ci) = *promoted;
                (ready, Some(ci))
            }
            Ok(BotDraft::Refused) => return Ok(false),
            Ok(BotDraft::Pending) => (pull, None),
            Err(error) => return Err(error),
        }
    } else {
        (pull, None)
    };
    if !auto_merge_on && !pull.draft && crate::merged::can_auto_complete_ready(task).await? {
        reviews.set_admission_refusal(task, None).await?;
        return crate::merged::schedule_ready_if_open(task).await;
    }

    let ci = if let Some(ci) = promoted_ci {
        record_ci(project, number, &head, &ci).await?;
        if let Some(failed) = ci.failure() {
            state::record_first_ci(task, project, number, &head, FirstCi::Failed(&failed)).await?;
        } else if ci.green {
            state::record_first_ci(task, project, number, &head, FirstCi::Passed).await?;
        }
        Some(ci)
    } else if pull.draft {
        None
    } else {
        let ci = match Ci::read(repository, &pull.base.name, head.clone()).await {
            Err(unread) if unread.code == orbit::UNREAD => {
                return Box::pin(policy_unread(
                    host, reviews, repository, task, &pull, unread,
                ))
                .await;
            }
            ci => ci?,
        };
        orbit::policy_read(&**reviews, repository, task).await?;
        record_ci(project, number, &head, &ci).await?;
        if let Some(failed) = ci.failure() {
            state::record_first_ci(task, project, number, &head, FirstCi::Failed(&failed)).await?;
        } else if ci.green {
            state::record_first_ci(task, project, number, &head, FirstCi::Passed).await?;
        }
        Some(ci)
    };

    // Red CI on the published head starts a fix-up round once every selected check settled, whichever check ended last;
    // so does red CI on the merge group GitHub evicted the green head from.
    let mut acted = false;
    if let Some(ci) = &ci {
        // A failed round leaves the head for a later event or tick; admission still goes on.
        let red = Box::pin(red_ci(repository, &pull, task, &recorded, ci, veto)).await;
        match &red {
            // The task waits for shared repairs of its base branch, for CI to run again or for a person, which its refusal
            // says.
            Ok(Red::Held) => return Ok(false),
            Ok(Red::Round(round)) => acted = *round,
            Ok(Red::Not) => {}
            Err(error) => tracing::warn!(task, code = error.code, "Red CI round did not start"),
        }
        // A task waiting for shared repairs keeps that refusal through a read that settles nothing. One waiting for CI
        // infrastructure to run its checks again keeps it only while they still run or the read failed: settled red CI
        // the task does not act on, ignored or past its rounds, is refused as admission says. A head that never gets a
        // check has none to wait for.
        if !acted {
            let awaited = !ci.green && !ci.no_checks();
            let unsettled = matches!(red, Err(_) | Ok(Red::Not)) && awaited;
            let refusal = reviews.admission_refusal(task).await?;
            let keeps = match refusal.as_deref() {
                Some(super::repairs::MAIN_RED) => {
                    red.is_err()
                        || awaited
                        || recorded.evicted_for_ci(&head)
                        || super::repairs::waiting(task, repository, &pull.base.name).await?
                }
                Some(super::red_ci::CI_INFRA_FAILURE | super::retry::CI_RETRY) => unsettled,
                _ => false,
            };
            if keeps {
                // Kept, but for this head.
                reviews.set_admission_refusal(task, refusal).await?;
                return Ok(false);
            }
        }
    }

    if !auto_merge_on {
        if !pull.draft
            && let Some(ci) = ci.as_ref().filter(|ci| ci.green)
            && crate::workflow::carry::hosted_pending(task, &head).await?
        {
            match super::verify_hosted(
                task,
                repository,
                pull.base.repo.as_ref().map(|repo| repo.id),
                ci,
            )
            .await
            {
                Ok(_) => {
                    if crate::merged::can_auto_complete_ready(task).await? {
                        crate::publish::record_ready_if_missing(task, chrono::Utc::now()).await?;
                        reviews.set_admission_refusal(task, None).await?;
                        return crate::merged::schedule_ready_if_open(task).await;
                    }
                }
                Err(refusal) if RECORDED.contains(&refusal.code) => {
                    refuse(&**reviews, task, refusal.code).await?;
                }
                Err(refusal) => return Err(refusal),
            }
        }
        return Ok(acted);
    }
    Ok(admit_task(host, reviews, repository, task, pull, Ok(ci)).await? || acted)
}

/// Red CI on the task's published head, or, when the head is settled green but GitHub evicted it from its merge queue
/// for `CI_FAILURE` or `CI_TIMEOUT`, on the merge group it destroyed. A green head GitHub never evicted is not red,
/// whatever failed on it before a rerun.
async fn red_ci(
    repository: &Repository,
    pull: &PullRequest,
    task: i64,
    recorded: &state::PullState,
    ci: &Ci,
    veto: Veto,
) -> HostResult<Red> {
    // Only a settled green head: a rerun still running may yet fail on the head itself.
    let evicted = ci.green && recorded.evicted_for_ci(&ci.head);
    let group = match recorded.evicted_group(&ci.head) {
        Some(group) if evicted => {
            Some(Ci::read(repository, &pull.base.name, commit(group)?).await?)
        }
        _ => None,
    };
    let (checked, read) = match (&group, evicted) {
        (Some(group), _)
            if super::red_ci::failing(
                &group.runs,
                &group.statuses,
                Checked::Group(&group.head),
            )
            .is_some() =>
        {
            (Checked::Group(&group.head), group)
        }
        // A merge-group rerun that cleared a non-PR failure turned the group green: do not fall back to a bare eviction wake.
        // Require the cleared retry's workflow run to belong to the evicted group (and not the PR head itself)
        // so an earlier cleared PR-head retry never suppresses recovery for a later bare eviction.
        (Some(group), true)
            if group.green
                && super::retry::read(
                    super::retry::Pull {
                        project: repository.project,
                        number: pull.number,
                    },
                    &ci.head,
                )
                .await?
                .is_some_and(|row| {
                    row.state == super::retry::State::Cleared
                        && group
                            .reported
                            .iter()
                            .any(|check| check.workflow_run() == Some(row.run))
                        && !ci
                            .reported
                            .iter()
                            .any(|check| check.workflow_run() == Some(row.run))
                }) =>
        {
            return Ok(Red::Not);
        }
        // A delivery waits for the destroyed group, which names the checks that failed, until a tick reads it.
        (None, true) if veto == Veto::Later => return Ok(Red::Not),
        // No failing group check to read: one round asks for a new commit, never a rerun.
        (_, true) => (
            Checked::Evicted(recorded.reason.as_deref().unwrap_or("CI_FAILURE")),
            ci,
        ),
        _ if ci.failure().is_some() => (Checked::Head, ci),
        _ => return Ok(Red::Not),
    };
    let eviction = match checked {
        Checked::Head => None,
        Checked::Group(_) | Checked::Evicted(_) => Some(EvictionCycle {
            cycle: recorded.queue_cycle,
            group: group.as_ref().map(|group| group.head.clone()),
        }),
    };
    super::red_ci::checks(RedCi {
        task,
        number: pull.number,
        head: &ci.head,
        head_branch: &pull.head.name,
        base_branch: &pull.base.name,
        repository,
        repository_id: pull.base.repo.as_ref().map(|repo| repo.id),
        checked,
        eviction,
        ci: read,
    })
    .await
}

/// A merge into the Project's default branch that GitHub shows: Tasks ends the task, also when its webhook was dropped.
/// A merge into another branch never reaches Tasks.
async fn merged(host: &dyn Host, project: i64, pull: &PullRequest) -> HostResult<()> {
    state::remove(project, pull.number).await?;
    let (Some(default), Some(merged_at)) = (default_branch(host, project).await?, pull.merged_at)
    else {
        return Ok(());
    };
    if pull.base.name != default {
        return Ok(());
    }
    crate::merged::PullRequests
        .merged(
            project,
            pull.number,
            Some(default),
            Commit::parse(&pull.head.sha),
            pull.merge_commit_sha.clone(),
            Some(merged_at),
        )
        .await?;
    Ok(())
}

/// Ends a pass whose read of what Orbit's `main` requires failed with `unread`: shows it on `task` when nothing else keeps
/// `pull` out, as the checks before CI decide, and answers the failure, so whatever started the pass comes again.
async fn policy_unread(
    host: &Arc<dyn Host>,
    reviews: &Arc<dyn TaskReviews>,
    repository: &Repository,
    task: i64,
    pull: &PullRequest,
    unread: Refusal,
) -> HostResult<bool> {
    tracing::warn!(
        project = repository.project,
        task,
        pr = pull.number,
        code = unread.code,
        reason = %unread.message,
        "Could not decide the pull request's admission"
    );
    // Only Orbit's own draft goes on by itself. A person's waits for them, and says so until it is no longer theirs.
    let managed = crate::workflow::draft(task)
        .await?
        .is_some_and(|draft| !draft.ready);
    if !pull.draft || managed {
        problem::settle(task, Decision::Redraft, None).await?;
    }
    if !pull.draft {
        // Its own answer is `unread` again, or the reason that comes first.
        admit_task(
            host,
            reviews,
            repository,
            task,
            pull.clone(),
            Err(unread.clone()),
        )
        .await?;
        return Err(unread);
    }
    let decided = eligible_with(
        &**reviews,
        task,
        repository,
        pull,
        Err(&unread),
        CiGate::Required,
    )
    .await;
    if managed && decided.is_err_and(|refusal| refusal.code == orbit::UNREAD) {
        Box::pin(orbit::show_unread(&**reviews, repository, task, pull)).await?;
    } else {
        orbit::hide_unread(&**reviews, task).await?;
    }
    Err(unread)
}

/// Admits the task's pull request, or the next one of its dependency group, to the merge queue, under the locks of every
/// task in the group. A refusal is recorded on the task it concerns; a queued pull request clears it. `ci` is what this
/// pass read, or why it could not.
async fn admit_task(
    host: &Arc<dyn Host>,
    reviews: &Arc<dyn TaskReviews>,
    repository: &Repository,
    task: i64,
    pull: PullRequest,
    ci: HostResult<Option<Ci>>,
) -> HostResult<bool> {
    let project = repository.project;
    let merged = pull.merged;
    let (group, lock) = loop {
        let group = dependency_group(&**host, project, task).await?;
        if merged && group.is_empty() {
            return Ok(false);
        }
        let mut ids = group.clone();
        if ids.is_empty() {
            ids.push(task);
        }
        ids.sort_unstable();
        let mut locks = Vec::with_capacity(ids.len());
        for id in ids {
            locks.push(host.lock(TASKS, &id.to_string()).await?);
        }
        // The group may have been registered while we waited.
        if group == dependency_group(&**host, project, task).await? {
            break (group, HostLock::new(locks));
        }
    };
    let mut target = task;
    let unread = ci.is_err();
    let admission = Admission {
        host,
        reviews,
        repository,
        group: &group,
        ci,
    };
    match Box::pin(admission.attempt(&mut target, pull, lock)).await {
        // Shown by the attempt, and read again as any failed read.
        Err(unread) if unread.code == orbit::UNREAD => Err(unread),
        Err(refusal) if RECORDED.contains(&refusal.code) => {
            if unread {
                // Something before CI keeps it out. That says more than the failed read, but less than a wait.
                problem::settle(target, Decision::Policy, None).await?;
                if orbit::waits(&**reviews, target).await? {
                    return Ok(false);
                }
            }
            refuse(&**reviews, target, refusal.code).await?;
            Ok(false)
        }
        Err(refusal) if IDLE.contains(&refusal.code) => Ok(false),
        result => result,
    }
}

struct Admission<'a> {
    host: &'a Arc<dyn Host>,
    reviews: &'a Arc<dyn TaskReviews>,
    repository: &'a Repository,
    group: &'a [i64],
    ci: HostResult<Option<Ci>>,
}

impl Admission<'_> {
    /// Every check before the queue, in order; `target` names the task a refusal concerns.
    async fn attempt(
        self,
        target: &mut i64,
        pull: PullRequest,
        lock: HostLock,
    ) -> HostResult<bool> {
        let (host, reviews, project) = (self.host, self.reviews, self.repository.project);
        auto_merge_enabled(&**host, project).await?;
        if publication(&**reviews, project, *target)
            .await?
            .map(|pr| pr.number)
            != Some(pull.number)
        {
            return Ok(false);
        }
        let repository = self.repository.clone();
        // The read this pass made refuses most pull requests already: only an admissible one costs a second read.
        if self.group.is_empty() {
            self.admissible(&repository, *target, &pull).await?;
        }
        // Read again under the lock, with the App's authorship confirmed.
        let pull = repository.pull(pull.number).await?;
        let (kind, pull) = if self.group.is_empty() {
            ("tasks.pr_merge", pull)
        } else {
            let merged = pull.merged;
            match next_in_group(&**reviews, &repository, self.group, *target, pull).await? {
                Some((next, pull)) => {
                    *target = next;
                    ("tasks.dependency_merge", pull)
                }
                // The group merged up to this task and has nothing next.
                None if merged => return Ok(false),
                None => {
                    return Err(Refusal::conflict(
                        "tasks.pr_merge.dependency_waiting",
                        "An earlier pull request of the task's dependency group has not merged yet.",
                    ));
                }
            }
        };
        let task = *target;
        let head = self.admissible(&repository, task, &pull).await?;
        let queue = admission_queue(&**host, &repository, &pull, &head).await?;
        match queue {
            QueueState::Queued => {
                crate::publish::record_queued(task, chrono::Utc::now()).await?;
                reviews.set_admission_refusal(task, None).await?;
                clear_merge_refused(task).await?;
                return Ok(false);
            }
            QueueState::Unavailable if pull.mergeable.is_none() => return Ok(false),
            QueueState::Unavailable => check_direct_merge_base(&**host, project, &pull).await?,
            QueueState::Available => {}
        }
        auto_merge_enabled(&**host, project).await?;
        let worker = Arc::clone(host);
        let recorder = Arc::clone(reviews);
        let group = self.group.to_vec();
        host.start_internal_operation(
            kind,
            lock,
            Box::pin(async move {
                let result = if queue == QueueState::Unavailable {
                    direct_merge(&*worker, &repository, &pull, &head).await
                } else {
                    let gate = orbit::Gate::Task {
                        reviews: &*recorder,
                        task,
                        group: &group,
                    };
                    enqueue(&*worker, &repository, &pull, head.clone(), gate).await
                };
                match &result {
                    Ok(()) => {
                        if queue != QueueState::Unavailable {
                            crate::publish::record_enqueued(task, chrono::Utc::now()).await?;
                        }
                        recorder.set_admission_refusal(task, None).await?;
                        clear_merge_refused(task).await?;
                    }
                    Err(refusal) if refusal.code == orbit::UNREAD => {
                        Box::pin(orbit::show_unread(&*recorder, &repository, task, &pull)).await?;
                    }
                    Err(refusal) if RECORDED.contains(&refusal.code) => {
                        recorder
                            .set_admission_refusal(task, Some(refusal.code.to_owned()))
                            .await?;
                        if is_permanent_merge_refusal_code(refusal.code) {
                            flag_merge_refused(task, &repository.name, pull.number, &head, refusal)
                                .await?;
                        }
                    }
                    Err(_) => {}
                }
                result
            }),
        )
        .await?;
        Ok(true)
    }

    /// [`Self::decide`], which also shows on the task that only an unread policy keeps its pull request out.
    async fn admissible(
        &self,
        repository: &Repository,
        task: i64,
        pull: &PullRequest,
    ) -> HostResult<Commit> {
        let decided = self.decide(repository, task, pull).await;
        if decided
            .as_ref()
            .is_err_and(|refusal| refusal.code == orbit::UNREAD)
        {
            Box::pin(orbit::show_unread(&**self.reviews, repository, task, pull)).await?;
        }
        decided
    }

    /// The checks on one read of task `task`'s pull request, in order, up to green CI: answers the head to admit.
    async fn decide(
        &self,
        repository: &Repository,
        task: i64,
        pull: &PullRequest,
    ) -> HostResult<Commit> {
        let (reviews, project) = (self.reviews, repository.project);
        if repository.author(pull).await? != Author::App {
            return Err(outside_author());
        }
        let branch = reviews.branch(&**self.host, task).await?;
        if !branch.is_some_and(|branch| branch.project == project && branch.name == pull.head.name)
        {
            return Err(outside_task());
        }
        admissible(
            &**self.host,
            &**reviews,
            task,
            repository,
            pull,
            self.ci.as_ref().map(Option::as_ref),
        )
        .await
    }
}

/// A pull request no task published: with `auto_merge` on, it is queued, or squash-merged where the default branch has
/// no merge queue, only when its live author is [`TRUSTED_AUTHOR_ID`], whose own pull requests count as reviewed, or the
/// Project's GitHub App with a trusted reviewer's approval of the exact head. Every other check matches a task's.
/// Nothing is recorded on a task.
async fn reconcile_standalone(
    host: &Arc<dyn Host>,
    reviews: &Arc<dyn TaskReviews>,
    repository: &Repository,
    number: u64,
    named: Option<(&Commit, &FailedCheck)>,
) -> HostResult<bool> {
    let project = repository.project;
    if !enabled(&**host, project).await? || !unpublished(&**reviews, project, number).await? {
        return Ok(false);
    }
    // Duplicate deliveries and the tick act on one pull request one at a time.
    let _lock = host.lock(TASKS, &format!("pr:{project}:{number}")).await?;
    let (pull, author, head) = {
        let _state = host.lock(TASKS, &state_lock(project, number)).await?;
        let pull = match repository.pull_any(number).await {
            Err(refusal) if refusal.code == outside_task().code => return Ok(false),
            pull => pull?,
        };
        if pull.merged {
            state::remove(project, number).await?;
            return Ok(false);
        }
        // A pull request closed unmerged keeps what was recorded for its head; only reopening it ends a dequeue's hold.
        if pull.state != "open" {
            state::closed(project, number).await?;
            return Ok(false);
        }
        if pull.draft {
            return Ok(false);
        }
        // Orbit's own repository says why it admits nothing, also when its Project has no default branch.
        let orbit = orbit::protects(&**host, repository).await?;
        if !orbit && default_branch(&**host, project).await?.as_ref() != Some(&pull.base.name) {
            return Ok(false);
        }
        let author = repository.author(&pull).await?;
        if author == Author::Other {
            return Ok(false);
        }
        if orbit && let Err(refusal) = orbit::target(&**host, repository, &pull).await {
            return standalone_refused(repository, number, refusal);
        }
        let head = commit(&pull.head.sha)?;
        if let Err(refusal) = observe(repository, &pull, &head).await {
            return standalone_refused(repository, number, refusal);
        }
        (pull, author, head)
    };
    record_named(project, number, &head, named).await?;
    let ci = match Ci::read(repository, &pull.base.name, head.clone()).await {
        Err(refusal) => return standalone_refused(repository, number, refusal),
        Ok(ci) => ci,
    };
    record_ci(project, number, &head, &ci).await?;
    if let Err(refusal) = standalone_admissible(&**host, repository, &pull, author, &ci).await {
        return standalone_refused(repository, number, refusal);
    }
    let queue = match admission_queue(&**host, repository, &pull, &head).await {
        Err(refusal) => return standalone_refused(repository, number, refusal),
        Ok(queue) => queue,
    };
    match queue {
        QueueState::Queued => return Ok(false),
        // GitHub has not computed it yet: the next event or tick reads it again.
        QueueState::Unavailable if pull.mergeable.is_none() => return Ok(false),
        QueueState::Unavailable | QueueState::Available => {}
    }
    if !enabled(&**host, project).await? {
        return Ok(false);
    }
    if queue == QueueState::Unavailable {
        return merge_standalone(&**host, repository, &pull, &head).await;
    }
    enqueue_standalone(&**host, &**reviews, repository, &pull, head).await
}

/// The checks on one read of a pull request no task published, whose `author` may be admitted, up to green CI.
pub(super) async fn standalone_admissible(
    host: &dyn Host,
    repository: &Repository,
    pull: &PullRequest,
    author: Author,
    ci: &Ci,
) -> HostResult<()> {
    unheld(repository, pull.number, &ci.head).await?;
    if pull.mergeable == Some(false) {
        return Err(conflicted(pull.number));
    }
    match author {
        Author::Trusted => {}
        Author::App if trusted_approval(repository, pull.number, &ci.head).await? => {}
        Author::App => {
            return Err(Refusal::conflict(
                "tasks.pr_merge.review_required",
                "No trusted reviewer approved the pull request head.",
            ));
        }
        Author::Other => return Err(outside_author()),
    }
    if orbit::protects(host, repository).await? {
        orbit::policy(ci)?;
    }
    if !ci.green {
        return Err(ci_not_green());
    }
    Ok(())
}

/// Refuses while a dequeue or a refused request holds `head`.
pub(super) async fn unheld(repository: &Repository, number: u64, head: &Commit) -> HostResult<()> {
    let recorded = state::read(repository.project, number).await?;
    let hold = if is_orbit(&repository.name) {
        recorded.settled_hold(head)
    } else {
        recorded.hold(head)
    };
    match hold {
        Some(hold) => Err(hold),
        None => Ok(()),
    }
}

/// Refuses once a task published pull request `number`: only that task admits it then.
pub(super) async fn unclaimed(
    reviews: &dyn TaskReviews,
    project: i64,
    number: u64,
) -> HostResult<()> {
    if unpublished(reviews, project, number).await? {
        Ok(())
    } else {
        Err(Refusal::conflict(
            "tasks.pr_merge.outside_task",
            "A task published this pull request, so only the task admits it.",
        ))
    }
}

/// Ends the admission of a pull request no task published. There is no task to record a refusal on, so the log says why
/// one of Orbit's own stays out and who can change that. A failed read goes to the caller, also one the log explains.
fn standalone_refused(repository: &Repository, number: u64, refusal: Refusal) -> HostResult<bool> {
    if !RECORDED.contains(&refusal.code) {
        return Err(refusal);
    }
    let (project, code) = (repository.project, refusal.code);
    if let Some((head, base)) = eviction::spent_pair(&refusal) {
        tracing::warn!(
            project,
            pr = number,
            head,
            base,
            code,
            "A merge conflict evicted the pull request again; it waits for a new head or a newer main"
        );
        return Ok(false);
    }
    if code == orbit::UNREAD {
        tracing::warn!(
            project,
            pr = number,
            code,
            reason = %refusal.message,
            "Could not decide the pull request's admission"
        );
        return Err(refusal);
    }
    if is_orbit(&repository.name) || code == orbit::PROJECT {
        tracing::info!(
            project,
            pr = number,
            code,
            reason = %refusal.message,
            "The pull request is not admitted"
        );
    } else {
        tracing::debug!(
            project,
            pr = number,
            code,
            "The pull request is not admitted"
        );
    }
    Ok(false)
}

/// Enqueues an admitted pull request no task published. A permanent refusal holds the head, so it is logged only once.
async fn enqueue_standalone(
    host: &dyn Host,
    reviews: &dyn TaskReviews,
    repository: &Repository,
    pull: &PullRequest,
    head: Commit,
) -> HostResult<bool> {
    let (project, pr) = (repository.project, pull.number);
    let gate = orbit::Gate::Standalone { reviews };
    match enqueue(host, repository, pull, head.clone(), gate).await {
        Err(refusal)
            if refusal.code == orbit::UNREAD || eviction::spent_pair(&refusal).is_some() =>
        {
            standalone_refused(repository, pr, refusal)
        }
        Ok(()) => {
            tracing::info!(
                project,
                pr,
                head = head.as_str(),
                "Queued a pull request no task published"
            );
            Ok(true)
        }
        Err(refusal) if RECORDED.contains(&refusal.code) => {
            tracing::warn!(
                project,
                pr,
                head = head.as_str(),
                code = refusal.code,
                reason = %refusal.message,
                "Could not enqueue a pull request no task published"
            );
            Ok(false)
        }
        Err(refusal) => Err(refusal),
    }
}

/// Squash-merges an admitted pull request no task published. A refusal holds the head, so it is logged only once.
async fn merge_standalone(
    host: &dyn Host,
    repository: &Repository,
    pull: &PullRequest,
    head: &Commit,
) -> HostResult<bool> {
    let (project, pr) = (repository.project, pull.number);
    match direct_merge(host, repository, pull, head).await {
        Ok(()) => {
            tracing::info!(
                project,
                pr,
                head = head.as_str(),
                "Merged a pull request no task published"
            );
            Ok(true)
        }
        Err(refusal) if RECORDED.contains(&refusal.code) => {
            tracing::warn!(
                project,
                pr,
                head = head.as_str(),
                code = refusal.code,
                "Could not merge a pull request no task published"
            );
            Ok(false)
        }
        Err(refusal) => Err(refusal),
    }
}

/// Whether a trusted reviewer approved exactly `head`, and no trusted reviewer's latest review requests changes.
async fn trusted_approval(repository: &Repository, number: u64, head: &Commit) -> HostResult<bool> {
    let submitted = repository
        .github
        .pull_reviews(number)
        .await
        .map_err(github_error)?;
    let config = laravel::config();
    let trusted = config.get::<TrustedReviewers>();
    Ok(approved(&submitted, head, |reviewer| {
        reviewer == TRUSTED_AUTHOR_ID
            || trusted
                .as_ref()
                .is_some_and(|trusted| trusted.allows(&repository.name, reviewer))
    }))
}

/// Each trusted reviewer's latest deciding review: at least one approves exactly `head`, and none requests changes.
fn approved(submitted: &[Review], head: &Commit, trusted: impl Fn(u64) -> bool) -> bool {
    let mut latest = std::collections::BTreeMap::new();
    for review in submitted {
        let Some(user) = review.user.as_ref().filter(|user| user.kind == "User") else {
            continue;
        };
        if trusted(user.id)
            && matches!(
                review.state.as_str(),
                "APPROVED" | "CHANGES_REQUESTED" | "DISMISSED"
            )
        {
            latest.insert(user.id, review);
        }
    }
    latest.values().any(|review| {
        review.state == "APPROVED" && review.commit_id.as_deref() == Some(head.as_str())
    }) && !latest
        .values()
        .any(|review| review.state == "CHANGES_REQUESTED")
}

async fn refuse(reviews: &dyn TaskReviews, task: i64, code: &str) -> HostResult<()> {
    reviews
        .set_admission_refusal(task, Some(code.to_owned()))
        .await
}

/// Clears a task's `MergeRefused` attention and any matching stored permanent merge/enqueue
/// admission refusal once its head-scoped hold is released (e.g. reopen or new commit).
async fn clear_merge_refusal_state(reviews: &dyn TaskReviews, task: i64) -> HostResult<()> {
    clear_merge_refused(task).await?;
    if reviews
        .admission_refusal(task)
        .await?
        .as_deref()
        .is_some_and(is_permanent_merge_refusal_code)
    {
        reviews.set_admission_refusal(task, None).await?;
    }
    Ok(())
}

/// Whether no task, open or ended, published pull request `number`.
async fn unpublished(reviews: &dyn TaskReviews, project: i64, number: u64) -> HostResult<bool> {
    Ok(reviews
        .published_tasks(project, TaskPublicationMatch::Number(number))
        .await?
        .is_empty())
}

fn commit(sha: &str) -> HostResult<Commit> {
    Commit::parse(sha).ok_or_else(|| github_error(Error::Response))
}

/// Conflict and red CI rounds, feedback and vetoes go on whatever the Project's `auto_merge`.
async fn conflicts_enabled(host: &dyn Host) -> HostResult<bool> {
    host.extension_enabled(TASKS).await
}

/// Queue admission also needs the Project's `auto_merge`.
async fn enabled(host: &dyn Host, project: i64) -> HostResult<bool> {
    Ok(conflicts_enabled(host).await? && auto_merge(host, project).await?)
}

async fn publication(
    reviews: &dyn TaskReviews,
    project: i64,
    task: i64,
) -> HostResult<Option<TaskPullRequest>> {
    Ok(reviews
        .merge_target(task)
        .await?
        .filter(|target| target.project == project)
        .and_then(|target| target.pull_request))
}

async fn next_in_group(
    reviews: &dyn TaskReviews,
    repository: &Repository,
    group: &[i64],
    event_task: i64,
    event_pull: PullRequest,
) -> HostResult<Option<(i64, PullRequest)>> {
    let mut event_was_merged = false;
    for &task in group {
        let pull = if task == event_task {
            if !event_pull.merged {
                return Ok(Some((task, event_pull)));
            }
            event_was_merged = true;
            continue;
        } else {
            let Some(pr) = publication(reviews, repository.project, task).await? else {
                return Ok(None);
            };
            repository.pull(pr.number).await?
        };
        if !pull.merged {
            return Ok(event_was_merged.then_some((task, pull)));
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const OLD: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn review(id: u64, state: &str, commit: &str) -> Review {
        serde_json::from_value(json!({
            "user": {"id": id, "login": format!("u{id}"), "type": "User"},
            "state": state, "commit_id": commit
        }))
        .unwrap()
    }

    #[test]
    fn only_a_trusted_approval_of_the_exact_head_admits_an_app_pull_request() {
        let head = Commit::parse(HEAD).unwrap();
        let trusted = |id| id == 1;
        assert!(!approved(&[], &head, trusted));
        assert!(approved(&[review(1, "APPROVED", HEAD)], &head, trusted));
        // An approval of an earlier head, or by an untrusted account, does not count.
        assert!(!approved(&[review(1, "APPROVED", OLD)], &head, trusted));
        assert!(!approved(&[review(2, "APPROVED", HEAD)], &head, trusted));
        // A comment keeps the approval; a later change request or dismissal replaces it.
        assert!(approved(
            &[review(1, "APPROVED", HEAD), review(1, "COMMENTED", HEAD)],
            &head,
            trusted
        ));
        assert!(!approved(
            &[review(1, "APPROVED", HEAD), review(1, "DISMISSED", HEAD)],
            &head,
            trusted
        ));
        let blocked = [
            review(1, "APPROVED", HEAD),
            review(3, "CHANGES_REQUESTED", OLD),
        ];
        assert!(!approved(&blocked, &head, |id| id == 1 || id == 3));
        assert!(approved(&blocked, &head, trusted));
    }

    #[test]
    fn a_draft_without_ci_promotes_only_when_reviewed_and_nothing_needs_a_check() {
        let head = Commit::parse(HEAD).unwrap();
        let draft = |reviewed: bool, needs_evidence: bool| -> crate::workflow::Draft {
            serde_json::from_value(json!({
                "head": HEAD, "needs_evidence": needs_evidence, "reviewed": reviewed, "ci": null, "ready": false,
            }))
            .unwrap()
        };
        // Every read here claims the proof, so only the checks and the scope decide.
        let ci = |repository: &str, runs, statuses, required: &[_]| {
            let mut ci =
                Ci::from_checks(repository, "main", head.clone(), runs, statuses, required);
            assert!(!ci.nothing_reports, "the checks alone prove nothing");
            ci.nothing_reports = true;
            ci
        };
        let plain = crate::objective::review("tests", "Verify");
        let hosted = TaskObjective {
            requires_hosted_ci: true,
            ..plain.clone()
        };
        let (none, needed) = ([plain.clone()], [plain, hosted]);
        let empty = ci("acme/panel", vec![], vec![], &[]);
        assert!(draft_no_checks_ready(
            &draft(true, false),
            &empty,
            Some(&none)
        ));
        // The task's objectives decide, also once the draft's own flag was spent.
        assert!(!draft_no_checks_ready(
            &draft(true, false),
            &empty,
            Some(&needed)
        ));
        assert!(!draft_no_checks_ready(
            &draft(true, true),
            &empty,
            Some(&none)
        ));
        assert!(!draft_no_checks_ready(
            &draft(false, false),
            &empty,
            Some(&none)
        ));

        let mut unproven = ci("acme/panel", vec![], vec![], &[]);
        unproven.nothing_reports = false;
        let run = |status: &str, conclusion: Option<&str>| -> orbit_github_repository::CheckRun {
            serde_json::from_value(json!({
                "id": 1, "name": "ci", "status": status, "conclusion": conclusion, "head_sha": HEAD
            }))
            .unwrap()
        };
        let status = |state: &str| -> orbit_github_repository::CommitStatus {
            serde_json::from_value(json!({"context": "ci", "state": state, "target_url": null}))
                .unwrap()
        };
        let required: orbit_github_repository::RequiredCheck =
            serde_json::from_value(json!({"context": "ci", "app_id": null})).unwrap();
        for (name, ci) in [
            ("unproven", unproven),
            ("orbit", ci("hardimpactdev/orbit", vec![], vec![], &[])),
            ("required", ci("acme/panel", vec![], vec![], &[required])),
            (
                "pending run",
                ci("acme/panel", vec![run("in_progress", None)], vec![], &[]),
            ),
            (
                "failed run",
                ci(
                    "acme/panel",
                    vec![run("completed", Some("failure"))],
                    vec![],
                    &[],
                ),
            ),
            (
                "pending status",
                ci("acme/panel", vec![], vec![status("pending")], &[]),
            ),
            (
                "failed status",
                ci("acme/panel", vec![], vec![status("failure")], &[]),
            ),
        ] {
            assert!(
                !draft_no_checks_ready(&draft(true, false), &ci, Some(&none)),
                "{name}"
            );
        }
    }
}
