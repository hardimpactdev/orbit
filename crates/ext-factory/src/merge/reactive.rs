use std::{collections::BTreeSet, sync::Arc};

use orbit_extension::{
    TaskPullRequest,
    task_merge::{ConflictCheck, MergeEvent, TaskPublicationMatch},
};

use super::{
    FACTORY, Host, HostLock, HostResult, PullRequest, Refusal, Repository, TASKS, TaskReviews,
    auto_merge_enabled, ci_green, dependency, enqueue, queued, repository, resolve_services,
    reviewed_head, settings,
};

pub(super) async fn github_event(project: i64, event: MergeEvent) -> HostResult<usize> {
    let (host, reviews) = resolve_services().await?;
    if let MergeEvent::Merged {
        number,
        merged_at: Some(merged_at),
        ..
    } = &event
        && host.extension_enabled(FACTORY).await?
    {
        reviews.record_merge(project, *number, *merged_at).await?;
    }
    if !conflicts_enabled(&*host).await? {
        return Ok(0);
    }

    let matching = match &event {
        MergeEvent::Checks { head, .. } => TaskPublicationMatch::Commit(head.clone()),
        MergeEvent::PullRequest { number, .. }
        | MergeEvent::Merged { number, .. }
        | MergeEvent::MergeGroup { number } => TaskPublicationMatch::Number(*number),
        MergeEvent::Push { branch, .. } => {
            // GitHub sends no pull request event when the target branch moves: a push to the Project's default branch
            // concerns every task publication of the Project.
            let default = host
                .project_by_id(project)
                .await?
                .and_then(|project| project.default_branch);
            if default.as_deref() != Some(branch.as_str()) {
                return Ok(0);
            }
            TaskPublicationMatch::Any
        }
        _ => return Ok(0),
    };
    let published: Vec<_> = reviews
        .published_tasks(project, matching)
        .await?
        .into_iter()
        .filter(|(_, number)| {
            !matches!(&event, MergeEvent::Checks { pulls, .. }
                if !pulls.is_empty() && !pulls.contains(number))
        })
        .collect();

    // A confirmed conflict comes first, with or without `auto_merge`. A task under repair is never admitted to the queue.
    let mut started = 0;
    let mut repairing = BTreeSet::new();
    if !matches!(
        event,
        MergeEvent::Merged { .. } | MergeEvent::MergeGroup { .. }
    ) {
        for &(task, number) in &published {
            match reviews
                .conflict_event(Arc::clone(&host), task, number)
                .await?
            {
                ConflictCheck::Started => {
                    started += 1;
                    repairing.insert(task);
                }
                ConflictCheck::Repairing => {
                    repairing.insert(task);
                }
                _ => {}
            }
        }
    }

    // Red CI on a published head starts a fix-up round once every check on it settled, whichever check ended last.
    if let MergeEvent::Checks { head, .. } = &event {
        for &(task, number) in &published {
            if repairing.contains(&task) {
                continue;
            }
            // A GitHub read that fails leaves the head for a later event; queue admission still goes on.
            match crate::feedback::checks(project, number, head).await {
                Ok(round) => started += usize::from(round),
                Err(error) => tracing::warn!(task, code = error.code, "Red CI round did not start"),
            }
        }
    }

    // Queue admission keeps its own policy: `auto_merge` on, a green check, and never on a push.
    let admits = match &event {
        MergeEvent::Checks { green, .. } => *green,
        MergeEvent::Push { .. } => false,
        _ => true,
    };
    if !admits || !enabled(&*host, project).await? {
        return Ok(started);
    }
    for (task, number) in published {
        if repairing.contains(&task) {
            continue;
        }
        started += usize::from(consider(&host, &reviews, project, task, number, &event).await?);
    }
    Ok(started)
}

pub(super) async fn task_published(task: i64) -> HostResult<()> {
    let (host, reviews) = resolve_services().await?;
    let Some(target) = reviews.merge_target(task).await? else {
        return Ok(());
    };
    let Some(TaskPullRequest { number, commit, .. }) = target.pull_request else {
        return Ok(());
    };
    // The task's own publication reads its pull request for a conflict first, with or without `auto_merge`.
    if !conflicts_enabled(&*host).await?
        || reviews
            .conflict_event(Arc::clone(&host), task, number)
            .await?
            != ConflictCheck::None
    {
        return Ok(());
    }
    if enabled(&*host, target.project).await? {
        let event = MergeEvent::PullRequest {
            number,
            head: commit,
        };
        consider(&host, &reviews, target.project, task, number, &event).await?;
    }
    Ok(())
}

/// Conflict rounds need Tasks and Factory, not `auto_merge`.
async fn conflicts_enabled(host: &dyn Host) -> HostResult<bool> {
    Ok(host.extension_enabled(FACTORY).await? && host.extension_enabled(TASKS).await?)
}

/// Queue admission also needs the Project's `auto_merge`.
async fn enabled(host: &dyn Host, project: i64) -> HostResult<bool> {
    Ok(conflicts_enabled(host).await? && settings::auto_merge(project).await?)
}

async fn consider(
    host: &Arc<dyn Host>,
    reviews: &Arc<dyn TaskReviews>,
    project: i64,
    task: i64,
    number: u64,
    event: &MergeEvent,
) -> HostResult<bool> {
    let advances_group = matches!(event, MergeEvent::Merged { .. });
    let (group, lock) = loop {
        let group = dependency::group(project, task).await?;
        if advances_group && group.is_empty() {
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
        // A manual dependency Operation may have registered the group while we waited.
        if group == dependency::group(project, task).await? {
            break (group, HostLock::new(locks));
        }
    };
    if !enabled(&**host, project).await?
        || publication(&**reviews, project, task)
            .await?
            .map(|pr| pr.number)
            != Some(number)
    {
        return Ok(false);
    }

    let attempt = async {
        let repository = repository(&**host, project).await?;
        let pull = repository.pull(number).await?;
        let expected = match event {
            MergeEvent::Checks { head, .. }
            | MergeEvent::PullRequest { head, .. }
            | MergeEvent::Merged { head, .. } => Some(head),
            MergeEvent::MergeGroup { .. } => None,
            _ => return Ok(false),
        };
        if expected.is_some_and(|head| head.as_str() != pull.head.sha)
            || advances_group != pull.merged
            || matches!(event, MergeEvent::Checks { branches, .. }
                if !branches.is_empty() && !branches.contains(&pull.head.name))
        {
            return Ok(false);
        }

        let (kind, task, pull) = if group.is_empty() {
            ("tasks.pr_merge", task, pull)
        } else {
            let Some((next, pull)) =
                next_in_group(&**reviews, &repository, &group, task, pull).await?
            else {
                return Ok(false);
            };
            ("tasks.dependency_merge", next, pull)
        };
        let branch = reviews.branch(&**host, task).await?;
        if !branch.is_some_and(|branch| branch.project == project && branch.name == pull.head.name)
        {
            return Ok(false);
        }
        let head = reviewed_head(&**reviews, task, &pull).await?;
        // A conflicted head never joins the queue: its conflict round, not admission, deals with it.
        if pull.mergeable == Some(false)
            || !ci_green(&repository, &head).await?
            || queued(&repository, &pull, &head).await?
        {
            return Ok(false);
        }
        auto_merge_enabled(&**host, project).await?;
        let worker = Arc::clone(host);
        host.start_internal_operation(
            kind,
            lock,
            Box::pin(async move { enqueue(&*worker, &repository, &pull, head).await }),
        )
        .await?;
        Ok::<_, Refusal>(true)
    };
    match attempt.await {
        Err(error)
            if matches!(
                error.code,
                "extension.disabled"
                    | "source.github_app_required"
                    | "tasks.pr_merge.auto_merge_off"
                    | "tasks.pr_merge.outside_author"
                    | "tasks.pr_merge.outside_task"
                    | "tasks.pr_merge.not_ready"
                    | "tasks.pr_merge.conflict"
                    | "tasks.pr_merge.review_required"
            ) =>
        {
            Ok(false)
        }
        result => result,
    }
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
