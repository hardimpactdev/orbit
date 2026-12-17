use std::collections::{BTreeMap, BTreeSet};

use laravel::config::Env;
use orbit_extension::{
    HostResult,
    task_merge::{FeedbackAdmission, GitHubFeedback, TRUSTED_REVIEWERS_ENV, TaskPublicationMatch},
};

use crate::merge::{self, TASKS, connected_repository, github_error, queued, resolve_services};

/// The internal Operation that sends a recorded fix-up round's turn, waking the task instance first when it sleeps.
pub(super) const DISPATCH: &str = "tasks.feedback_dispatch";

/// Gateway-owned repository allowlist for GitHub feedback, keyed by stable account ID.
#[derive(Clone, Debug, Default)]
pub(super) struct TrustedReviewers(BTreeMap<String, Option<BTreeSet<u64>>>);

impl TrustedReviewers {
    /// Loads `owner/repo:id,id;owner/repo:id`. Invalid or duplicate entries disable their repository.
    pub(super) fn from_env(env: &Env) -> Self {
        let Some(value) = env.get::<String>(TRUSTED_REVIEWERS_ENV) else {
            return Self::default();
        };
        let mut repositories = BTreeMap::new();
        for entry in value
            .split(';')
            .map(str::trim)
            .filter(|entry| !entry.is_empty())
        {
            let (repository, ids) = entry.split_once(':').unwrap_or((entry, ""));
            let ids = ids
                .split(',')
                .map(str::trim)
                .map(|id| {
                    let id = id.parse::<u64>().ok()?;
                    (id != 0).then_some(id)
                })
                .collect::<Option<BTreeSet<_>>>();
            repositories
                .entry(repository.trim().to_ascii_lowercase())
                .and_modify(|previous| *previous = None)
                .or_insert(ids);
        }
        Self(repositories)
    }

    fn allows(&self, repository: &str, reviewer: u64) -> bool {
        self.0
            .get(&repository.to_ascii_lowercase())
            .and_then(Option::as_ref)
            .is_some_and(|ids| ids.contains(&reviewer))
    }
}

pub(super) async fn handle(
    project: i64,
    number: u64,
    feedback: GitHubFeedback,
) -> HostResult<bool> {
    if !laravel::config()
        .get::<TrustedReviewers>()
        .is_some_and(|trusted| trusted.allows(&feedback.repository, feedback.reviewer))
    {
        return Ok(false);
    }
    match apply(project, number, feedback).await {
        Err(error)
            if matches!(
                error.code,
                "extension.disabled"
                    | "source.github_app_required"
                    | "tasks.pr_merge.outside_author"
                    | "tasks.pr_merge.outside_task"
            ) =>
        {
            Ok(false)
        }
        result => result,
    }
}

async fn apply(project: i64, number: u64, feedback: GitHubFeedback) -> HostResult<bool> {
    let (host, reviews) = resolve_services().await?;
    merge::enabled(&*host).await?;
    let matches = reviews
        .published_tasks(project, TaskPublicationMatch::Number(number))
        .await?;
    let [(task, _)] = matches.as_slice() else {
        return Ok(false);
    };
    let task = *task;
    let lock = host.lock(TASKS, &task.to_string()).await?;
    merge::enabled(&*host).await?;
    let Some(branch) = reviews
        .branch(&*host, task)
        .await?
        .filter(|branch| branch.project == project)
    else {
        return Ok(false);
    };
    let Some(publication) = reviews
        .merge_target(task)
        .await?
        .and_then(|target| target.pull_request)
        .filter(|pr| pr.number == number)
    else {
        return Ok(false);
    };
    if feedback
        .commit
        .as_ref()
        .is_some_and(|commit| *commit != publication.commit)
    {
        return Ok(false);
    }
    let repository = connected_repository(&*host, project).await?;
    if !repository.name.eq_ignore_ascii_case(&feedback.repository) {
        return Ok(false);
    }
    let pull = repository.pull(number).await?;
    if pull.state != "open"
        || pull.merged
        || pull.head.name != branch.name
        || pull.head.sha != publication.commit.as_str()
    {
        return Ok(false);
    }
    let admission = reviews.record_feedback(task, feedback).await?;
    if admission == FeedbackAdmission::Ignored {
        return Ok(false);
    }
    // Keep the local hold even if GitHub is unavailable. Redelivery can retry withdrawing the queue entry.
    if queued(&repository, &pull, &publication.commit).await? {
        repository
            .github
            .dequeue(&pull.node_id)
            .await
            .map_err(github_error)?;
    }
    // The round's turn may first wake the task instance, which can outlast the webhook request: it runs as its own
    // Operation under the task lock, so GitHub closing the delivery never drops it.
    let worker = std::sync::Arc::clone(&host);
    host.start_internal_operation(
        DISPATCH,
        lock,
        Box::pin(async move { reviews.dispatch_feedback(&*worker, task).await }),
    )
    .await?;
    Ok(admission == FeedbackAdmission::Recorded)
}
