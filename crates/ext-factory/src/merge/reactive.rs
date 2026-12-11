use std::sync::Arc;

use orbit_extension::{
    TaskPullRequest,
    task_merge::{MergeEvent, TaskPublicationMatch},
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
    if !enabled(&*host, project).await? {
        return Ok(0);
    }

    let matching = match &event {
        MergeEvent::Checks { head, .. } => TaskPublicationMatch::Commit(head.clone()),
        MergeEvent::PullRequest { number, .. }
        | MergeEvent::Merged { number, .. }
        | MergeEvent::MergeGroup { number } => TaskPublicationMatch::Number(*number),
        _ => return Ok(0),
    };
    let mut started = 0;
    for (task, number) in reviews.published_tasks(project, matching).await? {
        if let MergeEvent::Checks { pulls, .. } = &event
            && !pulls.is_empty()
            && !pulls.contains(&number)
        {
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
    if let Some(TaskPullRequest { number, commit, .. }) = target.pull_request
        && enabled(&*host, target.project).await?
    {
        let event = MergeEvent::PullRequest {
            number,
            head: commit,
        };
        consider(&host, &reviews, target.project, task, number, &event).await?;
    }
    Ok(())
}

async fn enabled(host: &dyn Host, project: i64) -> HostResult<bool> {
    Ok(host.extension_enabled(FACTORY).await?
        && host.extension_enabled(TASKS).await?
        && settings::auto_merge(project).await?)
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
        // Like `admit`, a conflicted head goes to a merge round first: its CI may stay red until it merges the base.
        if pull.mergeable != Some(false)
            && (!ci_green(&repository, &head).await? || queued(&repository, &pull, &head).await?)
        {
            return Ok(false);
        }
        auto_merge_enabled(&**host, project).await?;
        let worker = Arc::clone(host);
        let reviews = Arc::clone(reviews);
        host.start_internal_operation(
            kind,
            lock,
            Box::pin(
                async move { enqueue(&*worker, &*reviews, task, &repository, &pull, head).await },
            ),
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
