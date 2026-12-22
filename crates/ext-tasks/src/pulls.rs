//! Tasks' reactions to its pull requests on GitHub (`task/publish-and-merge`): one level-triggered reconciliation of each
//! task pull request ([`reactive`]), trusted reviewer feedback and red CI rounds ([`red_ci`]), the failures and holds
//! it remembers between reads ([`state`]), the shared repairs of a red base branch ([`repairs`]) and queue admission.
//!
//! Every reaction needs only the Tasks extension. Queue admission also needs the Factory's [`TaskMergePolicy`]: the
//! Project's `auto_merge` and its declared dependency groups.

use std::sync::{Arc, OnceLock};

use axum::http::StatusCode;
use futures::future::BoxFuture;
use orbit_extension::{
    GitHubQueueAccess, Host, HostLock, HostResult, OperationFacts, Refusal,
    task_merge::{
        LivePullRequest, MergeEvent, MergedPullRequest, PullRequestState, TaskMergePolicy,
        TaskMergeQueue, TaskReviews,
    },
};
use orbit_proto::instance_check::Commit;

use crate::github::{
    CheckRun, CommitStatus, Error, PullRequest, QueueState, Refresh, RepositoryClient,
};

mod reactive;
mod red_ci;
mod repairs;
mod state;

pub(crate) use red_ci::TrustedReviewers;

/// The extension that owns [`TaskMergePolicy`].
const FACTORY: &str = "factory";
pub(super) const TASKS: &str = crate::SLUG;

/// The GitHub account whose own same-repository pull requests to the default branch count as reviewed: Orbit's owner,
/// `nckrtl`, matched by the stable account ID of the pull request's author, never by a commit email or display name.
pub(super) const TRUSTED_AUTHOR_ID: u64 = 18_613_261;

/// GitHub Actions' App ID: the only App whose `Required checks` run counts.
const GITHUB_ACTIONS_APP_ID: u64 = 15_368;

/// The aggregate job a repository's GitHub Actions CI reports last, when it has one.
const REQUIRED_CHECKS: &str = "Required checks";

/// How often [`PullRequestReactions::reconcile_tick`] runs.
pub(crate) const RECONCILE_PERIOD: std::time::Duration = std::time::Duration::from_secs(600);

/// The Tasks-owned task merge queue: GitHub deliveries, publications and conflict reads of task pull requests, queue
/// admission, the periodic reconciliation and the shared repairs of a red base branch.
#[derive(Debug, Clone, Copy, Default)]
pub struct PullRequestReactions;

impl PullRequestReactions {
    /// Reads every open task publication, and with `auto_merge` every open pull request of the Project, again: a
    /// dropped webhook or a mergeability GitHub computed later is picked up on the next tick.
    ///
    /// # Errors
    ///
    /// Returns a refusal when the Gateway services or the Project list cannot be read.
    pub async fn reconcile_tick(self) -> HostResult<()> {
        reactive::reconcile_tick().await
    }

    /// Ends the shared repairs whose task finished while the Gateway was down or Tasks was off.
    ///
    /// # Errors
    ///
    /// Returns a refusal when the shared repairs cannot be read.
    pub async fn reconcile_repairs(self) -> HostResult<()> {
        repairs::reconcile().await
    }

    /// Ends Project `project`'s shared repairs whose task finished, so a later failure of the same check opens a new one.
    /// When one ended, the task pull requests that waited for it are read again now, in the background, not at the next
    /// tick.
    ///
    /// # Errors
    ///
    /// Returns a refusal when the shared repairs cannot be read or updated.
    pub async fn finish_repairs(self, host: &dyn Host, project: i64) -> HostResult<()> {
        if repairs::finish(host, project).await? {
            reactive::reconcile_project_soon(project);
        }
        Ok(())
    }
}

impl TaskMergeQueue for PullRequestReactions {
    fn github_event(&self, project: i64, event: MergeEvent) -> BoxFuture<'_, HostResult<usize>> {
        Box::pin(async move {
            match event {
                MergeEvent::Feedback { number, feedback } => {
                    red_ci::handle(project, number, feedback)
                        .await
                        .map(usize::from)
                }
                event => reactive::github_event(project, event).await,
            }
        })
    }

    fn task_published(&self, task: i64) -> BoxFuture<'_, HostResult<()>> {
        Box::pin(reactive::task_published(task))
    }

    fn conflict_pull(
        &self,
        project: i64,
        number: u64,
    ) -> BoxFuture<'_, HostResult<LivePullRequest>> {
        Box::pin(async move {
            let (host, _) = services().await?;
            let repository = connected_repository(&*host, project).await?;
            let pull = repository.pull(number).await?;
            let commit =
                |sha: &str| Commit::parse(sha).ok_or_else(|| github_error(Error::Response));
            let head = commit(&pull.head.sha)?;
            let base = commit(&pull.base.sha)?;
            let tip = repository
                .github
                .branch_head(&pull.base.name)
                .await
                .map_err(github_error)?;
            // Only `Open` counts: a closed pull request is neither open nor taken for merged here.
            let open = state(&pull)? == PullRequestState::Open;
            let queued =
                open && queue_state(&repository, &pull, &head).await? == QueueState::Queued;
            Ok(LivePullRequest {
                number: pull.number,
                head,
                head_branch: pull.head.name,
                base,
                base_branch: pull.base.name,
                base_tip: commit(&tip)?,
                open,
                draft: pull.draft,
                mergeable: pull.mergeable,
                queued,
            })
        })
    }

    fn pull_state(&self, project: i64, number: u64) -> BoxFuture<'_, HostResult<PullRequestState>> {
        Box::pin(async move {
            let (host, _) = services().await?;
            let repository = connected_repository(&*host, project).await?;
            state(&repository.pull(number).await?)
        })
    }

    fn withdraw(&self, project: i64, number: u64) -> BoxFuture<'_, HostResult<()>> {
        Box::pin(async move {
            let (host, _) = services().await?;
            let repository = connected_repository(&*host, project).await?;
            let pull = repository.pull(number).await?;
            let head =
                Commit::parse(&pull.head.sha).ok_or_else(|| github_error(Error::Response))?;
            if queue_state(&repository, &pull, &head).await? == QueueState::Queued {
                repository
                    .github
                    .dequeue(&pull.node_id)
                    .await
                    .map_err(github_error)?;
            }
            Ok(())
        })
    }

    fn close_pull_request(
        &self,
        project: i64,
        number: u64,
    ) -> BoxFuture<'_, HostResult<PullRequestState>> {
        Box::pin(close(project, number))
    }

    fn start(&self, task: i64, pull_request: u64) -> BoxFuture<'_, HostResult<OperationFacts>> {
        Box::pin(async move {
            let (host, reviews) = services().await?;
            if pull_request == 0 {
                return Err(outside_task());
            }
            // Share the lifecycle lock so the task cannot be cancelled while admission is in flight.
            let lock = host.try_lock(TASKS, &task.to_string())?;
            let worker = Arc::clone(&host);
            host.start_internal_operation(
                "tasks.pr_merge",
                lock,
                Box::pin(async move { single(&*worker, &*reviews, task, pull_request).await }),
            )
            .await
        })
    }
}

/// `task:cancel`'s close of the task's pull request (`task/cancel`): takes it out of the merge queue when it is queued,
/// then closes it. A merged pull request is never closed and answers its merge; one already closed needs nothing.
///
/// A pull request Orbit can never close (no GitHub connection, gone, outside the Project's repository or not opened by
/// the Orbit GitHub App) is logged and answered as closed, so a task is never left uncancellable. A failure that may
/// pass (GitHub unreachable, `5xx`, rate limits, a failed token mint) refuses with `github.unavailable`, so the caller
/// changes nothing.
async fn close(project: i64, number: u64) -> HostResult<PullRequestState> {
    let (host, _) = services().await?;
    let permanent = |reason: &str| {
        tracing::warn!(
            project,
            number,
            reason,
            "Could not close the task pull request; cancelling without it"
        );
        Ok(PullRequestState::ClosedUnmerged)
    };
    let repository = match connected_repository(&*host, project).await {
        Ok(repository) => repository,
        Err(refusal) if refusal.status >= 500 => return Err(crate::conflict::github_unavailable()),
        Err(refusal) => return permanent(refusal.code),
    };
    let read = |number| {
        let repository = &repository;
        async move {
            let pull = match repository.github.pull_request(number).await {
                Ok(pull) => pull,
                Err(Error::Http(StatusCode::NOT_FOUND | StatusCode::GONE)) => {
                    return Ok(Err("not_found"));
                }
                Err(_) => return Err(crate::conflict::github_unavailable()),
            };
            if !same_repository(&pull, &repository.name) {
                return Ok(Err(outside_task().code));
            }
            match repository.author(&pull).await {
                Ok(Author::App) => Ok(Ok(pull)),
                Ok(_) => Ok(Err(outside_author().code)),
                Err(_) => Err(crate::conflict::github_unavailable()),
            }
        }
    };
    let pull = match read(number).await? {
        Ok(pull) => pull,
        Err(reason) => return permanent(reason),
    };
    let unavailable = |_| crate::conflict::github_unavailable();
    let live = state(&pull).map_err(unavailable)?;
    if live != PullRequestState::Open {
        return Ok(live);
    }
    let head = Commit::parse(&pull.head.sha).ok_or_else(crate::conflict::github_unavailable)?;
    if queue_state(&repository, &pull, &head)
        .await
        .map_err(unavailable)?
        == QueueState::Queued
    {
        repository
            .github
            .dequeue(&pull.node_id)
            .await
            .map_err(|_| crate::conflict::github_unavailable())?;
    }
    match repository.github.close_pull_request(number).await {
        Ok(()) => Ok(PullRequestState::ClosedUnmerged),
        // GitHub refuses to close a pull request that merged or closed meanwhile: its live state is the answer.
        Err(Error::Http(StatusCode::UNPROCESSABLE_ENTITY)) => match read(number).await? {
            Ok(pull) => match state(&pull).map_err(unavailable)? {
                PullRequestState::Open => Err(crate::conflict::github_unavailable()),
                ended => Ok(ended),
            },
            Err(reason) => permanent(reason),
        },
        Err(Error::Http(StatusCode::NOT_FOUND | StatusCode::GONE)) => permanent("not_found"),
        Err(_) => Err(crate::conflict::github_unavailable()),
    }
}

/// Whether GitHub shows `pull` open, closed unmerged or merged. Only GitHub's own `merged` answer is a merge; a closed
/// pull request without it is closed unmerged. A merged answer without its time is no answer.
pub(crate) fn state(pull: &PullRequest) -> HostResult<PullRequestState> {
    if pull.merged {
        let merged_at = pull
            .merged_at
            .ok_or_else(|| github_error(Error::Response))?;
        return Ok(PullRequestState::Merged(MergedPullRequest {
            base_branch: pull.base.name.clone(),
            head: Commit::parse(&pull.head.sha),
            merged_at,
            merge_commit_sha: pull.merge_commit_sha.clone(),
        }));
    }
    Ok(if pull.state == "open" {
        PullRequestState::Open
    } else {
        PullRequestState::ClosedUnmerged
    })
}

async fn services() -> HostResult<(Arc<dyn Host>, Arc<dyn TaskReviews>)> {
    let (host, reviews) = resolve_services().await?;
    enabled(&*host).await?;
    Ok((host, reviews))
}

pub(super) async fn resolve_services() -> HostResult<(Arc<dyn Host>, Arc<dyn TaskReviews>)> {
    let host = laravel::resolve::<dyn Host>()
        .await
        .map_err(service_error)?;
    Ok((host.into(), Arc::new(crate::merge::Reviews)))
}

async fn single(
    host: &dyn Host,
    reviews: &dyn TaskReviews,
    task: i64,
    number: u64,
) -> HostResult<()> {
    let branch = reviews.branch(host, task).await?.ok_or_else(outside_task)?;
    if !host_policy(host)
        .await?
        .dependency_group(branch.project, task)
        .await?
        .is_empty()
    {
        return Err(Refusal::conflict(
            "tasks.pr_merge.dependency_group",
            "This task pull request must merge in its dependency group.",
        ));
    }
    let repository = repository(host, branch.project).await?;
    let pull = repository.pull(number).await?;
    if pull.head.name != branch.name {
        return Err(outside_task());
    }
    admit(host, reviews, task, &repository, &pull).await
}

/// One connection to a Project's repository. A reconciliation pass shares it, so clones share the App bot's account ID
/// once read.
#[derive(Clone)]
pub(super) struct Repository {
    pub(super) github: RepositoryClient,
    pub(super) project: i64,
    pub(super) name: String,
    app_slug: String,
    bot: Arc<OnceLock<u64>>,
}

async fn repository(host: &dyn Host, project: i64) -> HostResult<Repository> {
    auto_merge_enabled(host, project).await?;
    connected_repository(host, project).await
}

pub(super) async fn connected_repository(host: &dyn Host, project: i64) -> HostResult<Repository> {
    let GitHubQueueAccess {
        api,
        repository: name,
        app_slug,
        token,
    } = host.github_queue_access(project).await?;
    // The App bot's account is the App's, so a token minted again after a reinstall keeps the bot ID read with this one.
    let github = RepositoryClient::new(&api, &name, token.expose())
        .map_err(github_error)?
        .with_refresh(Refresh::new(move || Box::pin(refreshed_access(project))));
    Ok(Repository {
        github,
        project,
        name,
        app_slug,
        bot: Arc::default(),
    })
}

/// The token of fresh merge-queue access, once GitHub refused the cached one.
async fn refreshed_access(project: i64) -> Option<String> {
    let host = laravel::resolve::<dyn Host>().await.ok()?;
    match host.refresh_github_queue_access(project).await {
        Ok(access) => Some(access.token.expose().to_owned()),
        Err(error) => {
            tracing::warn!(
                project,
                code = error.code,
                "Could not mint merge-queue access again after GitHub refused it"
            );
            None
        }
    }
}

/// Who opened a pull request, read from its live author only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Author {
    /// The Project's GitHub App bot.
    App,
    /// [`TRUSTED_AUTHOR_ID`], a GitHub user.
    Trusted,
    /// Anyone else.
    Other,
}

impl Repository {
    /// Reads a pull request whose head and base are both in the Project's repository, whoever opened it.
    pub(super) async fn pull_any(&self, number: u64) -> HostResult<PullRequest> {
        let pull = self
            .github
            .pull_request(number)
            .await
            .map_err(github_error)?;
        if !same_repository(&pull, &self.name) {
            return Err(outside_task());
        }
        Ok(pull)
    }

    /// [`Self::pull_any`], refused unless the Orbit GitHub App opened it.
    pub(super) async fn pull(&self, number: u64) -> HostResult<PullRequest> {
        let pull = self.pull_any(number).await?;
        if self.author(&pull).await? != Author::App {
            return Err(outside_author());
        }
        Ok(pull)
    }

    /// Classifies the pull request's author. Only an author that looks like the App bot costs a read, once per
    /// connection, to confirm the bot's account ID.
    pub(super) async fn author(&self, pull: &PullRequest) -> HostResult<Author> {
        if pull.user.kind == "User" && pull.user.id == TRUSTED_AUTHOR_ID {
            return Ok(Author::Trusted);
        }
        if !self.looks_like_app(pull) {
            return Ok(Author::Other);
        }
        let bot = if let Some(&bot) = self.bot.get() {
            bot
        } else {
            let bot = self
                .github
                .app_bot(&self.app_slug)
                .await
                .map_err(github_error)?;
            *self.bot.get_or_init(|| bot.id)
        };
        Ok(if bot == pull.user.id {
            Author::App
        } else {
            Author::Other
        })
    }

    /// Whether the author's type and login are the App bot's, before its ID is checked.
    pub(super) fn looks_like_app(&self, pull: &PullRequest) -> bool {
        pull.user.kind == "Bot"
            && pull
                .user
                .login
                .eq_ignore_ascii_case(&format!("{}[bot]", self.app_slug))
    }
}

async fn admit(
    host: &dyn Host,
    reviews: &dyn TaskReviews,
    task: i64,
    repository: &Repository,
    pull: &PullRequest,
) -> HostResult<()> {
    let head = reviewed_head(reviews, task, pull).await?;
    if let Some(hold) = state::read(repository.project, pull.number)
        .await?
        .hold(&head)
    {
        return Err(hold);
    }
    if pull.mergeable == Some(false) {
        return Err(conflicted(pull.number));
    }
    if !ci_green(repository, &head).await? {
        return Err(ci_not_green());
    }
    match queue_state(repository, pull, &head).await? {
        QueueState::Queued => Ok(()),
        QueueState::Unavailable => {
            check_direct_merge_base(host, repository.project, pull).await?;
            direct_merge(host, repository, pull, &head).await
        }
        QueueState::Available => enqueue(host, repository, pull, head).await,
    }
}

async fn reviewed_head(
    reviews: &dyn TaskReviews,
    task: i64,
    pull: &PullRequest,
) -> HostResult<Commit> {
    if pull.state != "open" || pull.draft || pull.merged {
        return Err(Refusal::conflict(
            "tasks.pr_merge.not_ready",
            "The pull request must be open and ready for review.",
        ));
    }
    let head = Commit::parse(&pull.head.sha).ok_or_else(|| github_error(Error::Response))?;
    if !reviews.approved(task, &head).await? {
        return Err(Refusal::conflict(
            "tasks.pr_merge.review_required",
            "The task has no approved review receipt for the pull request head.",
        ));
    }
    Ok(head)
}

async fn ci_green(repository: &Repository, head: &Commit) -> HostResult<bool> {
    let github = &repository.github;
    let (runs, statuses) = futures::try_join!(
        github.check_runs(head.as_str()),
        github.commit_statuses(head.as_str()),
    )
    .map_err(github_error)?;
    Ok(green_ci(&runs, &statuses))
}

/// The merge queue state of `pull` at `head`: queued, admissible to its base branch's queue, or without a queue.
pub(super) async fn queue_state(
    repository: &Repository,
    pull: &PullRequest,
    head: &Commit,
) -> HostResult<QueueState> {
    repository
        .github
        .queue_state(&pull.node_id, head.as_str())
        .await
        .map_err(github_error)
}

async fn default_branch(host: &dyn Host, project: i64) -> HostResult<Option<String>> {
    Ok(host
        .project_by_id(project)
        .await?
        .and_then(|project| project.default_branch))
}

// GitHub's expected SHA guards only the head. A retargeted PR can still have an approved head.
async fn check_direct_merge_base(
    host: &dyn Host,
    project: i64,
    pull: &PullRequest,
) -> HostResult<()> {
    if default_branch(host, project).await?.as_deref() != Some(pull.base.name.as_str()) {
        return Err(outside_task());
    }
    Ok(())
}

async fn direct_merge(
    host: &dyn Host,
    repository: &Repository,
    pull: &PullRequest,
    head: &Commit,
) -> HostResult<()> {
    if pull.mergeable != Some(true) {
        return Err(Refusal::conflict(
            "tasks.pr_merge.mergeability_unknown",
            "GitHub has not confirmed that the pull request can be merged.",
        ));
    }
    auto_merge_enabled(host, repository.project).await?;
    match repository
        .github
        .squash_merge(pull.number, head.as_str())
        .await
    {
        Ok(()) => Ok(()),
        // A 409 means the expected head changed. Let the next read check its review and CI.
        Err(Error::Http(status)) if status.is_client_error() && status != StatusCode::CONFLICT => {
            state::record_dequeue(
                repository.project,
                pull.number,
                head,
                Some(state::DIRECT_MERGE_REFUSED),
            )
            .await?;
            Err(state::direct_merge_refused(head))
        }
        Err(error) => Err(github_error(error)),
    }
}

async fn enqueue(
    host: &dyn Host,
    repository: &Repository,
    pull: &PullRequest,
    head: Commit,
) -> HostResult<()> {
    if pull.mergeable == Some(false) {
        return Err(conflicted(pull.number));
    }
    auto_merge_enabled(host, repository.project).await?;
    // GitHub checks the expected head as part of the mutation, including pushes after the REST reads.
    match repository
        .github
        .enqueue(&pull.node_id, head.as_str())
        .await
    {
        // A new queue cycle: what GitHub said when it last dequeued the head no longer applies.
        Ok(_) => state::release_dequeue(repository.project, pull.number).await,
        Err(Error::GraphQl) => {
            // Mergeability can be unknown on the first read or change as the base advances.
            let current = repository.pull(pull.number).await?;
            if current.state == "open"
                && !current.draft
                && !current.merged
                && current.head == pull.head
                && current.mergeable == Some(false)
            {
                return Err(conflicted(pull.number));
            }
            // The base branch's merge queue may have been turned off since the queue read.
            if matches!(
                queue_state(repository, pull, &head).await,
                Ok(QueueState::Unavailable)
            ) {
                return Err(merge_queue_unavailable());
            }
            Err(github_error(Error::GraphQl))
        }
        Err(error) => Err(github_error(error)),
    }
}

/// The merge queue never admits a conflicted pull request. Tasks resolves the conflict in its own round, which a signed
/// event or `task:resolve-conflicts` starts.
fn conflicted(number: u64) -> Refusal {
    Refusal::conflict(
        "tasks.pr_merge.conflict",
        format!(
            "GitHub reports a merge conflict on pull request #{number}. A conflict round resolves it; use task:resolve-conflicts if none started."
        ),
    )
}

/// Standalone pull requests need a queue. A task enqueue can also lose its queue mid-mutation.
pub(super) fn merge_queue_unavailable() -> Refusal {
    Refusal::conflict(
        "tasks.pr_merge.merge_queue_unavailable",
        "GitHub's merge queue is not enabled for the pull request's base branch.",
    )
}

fn same_repository(pull: &PullRequest, repository: &str) -> bool {
    match (&pull.head.repo, &pull.base.repo) {
        (Some(head), Some(base)) => {
            head.id != 0
                && head.id == base.id
                && head.full_name.eq_ignore_ascii_case(repository)
                && base.full_name.eq_ignore_ascii_case(repository)
        }
        _ => false,
    }
}

fn ci_not_green() -> Refusal {
    Refusal::conflict(
        "tasks.pr_merge.ci_not_green",
        "CI has not passed on the pull request head.",
    )
}

/// Green CI on a head: every check run completed as `success`, `neutral` or `skipped`, every commit status `success`,
/// and at least one of them a `success`. When a run is named `Required checks`, the aggregate job of the repository's
/// GitHub Actions CI, only a successful one that GitHub Actions itself reported counts: another App's run of that name
/// never satisfies it.
fn green_ci(runs: &[CheckRun], statuses: &[CommitStatus]) -> bool {
    let required_from_actions = runs
        .iter()
        .filter(|run| run.name == REQUIRED_CHECKS)
        .all(|run| run.app.as_ref().map(|app| app.id) == Some(GITHUB_ACTIONS_APP_ID));
    // GitHub accepts neutral and skipped jobs for branch protection. Still require a successful
    // check or status so an untested commit cannot pass on an empty or entirely skipped CI run.
    required_from_actions
        && (runs
            .iter()
            .any(|run| run.conclusion.as_deref() == Some("success"))
            || !statuses.is_empty())
        && runs.iter().all(|run| {
            run.status == "completed"
                && matches!(
                    run.conclusion.as_deref(),
                    Some("success" | "neutral" | "skipped")
                )
        })
        && statuses.iter().all(|status| status.state == "success")
}

/// Refuses unless the Tasks extension is enabled: every reaction needs it, and nothing else.
pub(super) async fn enabled(host: &dyn Host) -> HostResult<()> {
    if !host.extension_enabled(TASKS).await? {
        return Err(disabled(TASKS));
    }
    Ok(())
}

/// Refuses unless queue admission can run: Tasks and the Factory, which owns `auto_merge`, are both enabled.
async fn admission_enabled(host: &dyn Host) -> HostResult<()> {
    enabled(host).await?;
    if !host.extension_enabled(FACTORY).await? {
        return Err(disabled(FACTORY));
    }
    Ok(())
}

fn disabled(extension: &str) -> Refusal {
    Refusal::conflict(
        "extension.disabled",
        format!("The {extension} extension is disabled."),
    )
}

/// The Factory's merge queue policy. Refused as `extension.disabled` when the Factory is disabled or not installed.
async fn host_policy(host: &dyn Host) -> HostResult<Arc<dyn TaskMergePolicy>> {
    admission_enabled(host).await?;
    laravel::resolve::<dyn TaskMergePolicy>()
        .await
        .map(Into::into)
        .map_err(|_| disabled(FACTORY))
}

/// Whether Project `project` admits pull requests to the merge queue: never while the Factory is disabled or not
/// installed.
pub(super) async fn auto_merge(host: &dyn Host, project: i64) -> HostResult<bool> {
    match host_policy(host).await {
        Ok(policy) => policy.auto_merge(project).await,
        Err(refusal) if refusal.code == "extension.disabled" => Ok(false),
        Err(refusal) => Err(refusal),
    }
}

/// Every Project with `auto_merge` on; none while the Factory is disabled or not installed.
pub(super) async fn auto_merge_projects(host: &dyn Host) -> HostResult<Vec<i64>> {
    match host_policy(host).await {
        Ok(policy) => policy.auto_merge_projects().await,
        Err(refusal) if refusal.code == "extension.disabled" => Ok(Vec::new()),
        Err(refusal) => Err(refusal),
    }
}

/// The dependency group `task` belongs to, in merge order; none while the Factory is disabled or not installed.
pub(super) async fn dependency_group(
    host: &dyn Host,
    project: i64,
    task: i64,
) -> HostResult<Vec<i64>> {
    match host_policy(host).await {
        Ok(policy) => policy.dependency_group(project, task).await,
        Err(refusal) if refusal.code == "extension.disabled" => Ok(Vec::new()),
        Err(refusal) => Err(refusal),
    }
}

async fn auto_merge_enabled(host: &dyn Host, project: i64) -> HostResult<()> {
    admission_enabled(host).await?;
    if !auto_merge(host, project).await? {
        return Err(Refusal::conflict(
            "tasks.pr_merge.auto_merge_off",
            "The Project has auto_merge off.",
        ));
    }
    Ok(())
}

fn outside_author() -> Refusal {
    Refusal::conflict(
        "tasks.pr_merge.outside_author",
        "The Orbit GitHub App did not open this pull request.",
    )
}

fn outside_task() -> Refusal {
    Refusal::conflict(
        "tasks.pr_merge.outside_task",
        "The pull request does not belong to a provisioned Orbit task.",
    )
}

pub(super) fn github_error(error: Error) -> Refusal {
    Refusal::new(502, "tasks.pr_merge.github", error.to_string())
}

fn service_error(_: laravel::Error) -> Refusal {
    Refusal::new(500, "internal", "Could not resolve a task merge service.")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn losing_the_queue_during_enqueue_reports_a_conflict() {
        let refusal = merge_queue_unavailable();
        assert_eq!(refusal.status, 409);
        assert_eq!(refusal.code, "tasks.pr_merge.merge_queue_unavailable");
    }

    #[test]
    fn a_closed_pull_request_is_merged_only_on_githubs_own_merged_answer() {
        let pull = |state: &str, merged: bool, merged_at: Option<&str>| -> PullRequest {
            serde_json::from_value(serde_json::json!({
                "number": 7, "node_id": "PR_7",
                "user": {"id": 18, "login": "orbit-acme[bot]", "type": "Bot"},
                "head": {"ref": "task", "sha": "0123456789abcdef0123456789abcdef01234567", "repo": null},
                "base": {"ref": "main", "sha": "0123456789abcdef0123456789abcdef01234568", "repo": null},
                "state": state, "draft": false, "merged": merged, "merged_at": merged_at,
                "merge_commit_sha": "fedcba9876543210fedcba9876543210fedcba98",
            }))
            .unwrap()
        };
        assert_eq!(
            state(&pull("open", false, None)).unwrap(),
            PullRequestState::Open
        );
        assert_eq!(
            state(&pull("closed", false, None)).unwrap(),
            PullRequestState::ClosedUnmerged
        );
        let PullRequestState::Merged(merged) =
            state(&pull("closed", true, Some("2026-12-20T10:00:00Z"))).unwrap()
        else {
            panic!("a merged pull request");
        };
        assert_eq!(merged.base_branch, "main");
        assert_eq!(
            merged.merge_commit_sha.as_deref(),
            Some("fedcba9876543210fedcba9876543210fedcba98")
        );
        // A merged answer without its time is no answer: never assumed.
        assert!(state(&pull("closed", true, None)).is_err());
    }

    #[test]
    fn green_ci_requires_a_success_and_refuses_failed_or_unfinished_signals() {
        let mut run = CheckRun {
            name: "test".into(),
            head_sha: "a".repeat(40),
            status: "completed".into(),
            conclusion: Some("skipped".into()),
            app: None,
            id: None,
            details_url: None,
        };
        let mut status = CommitStatus {
            context: "build".into(),
            state: "success".into(),
            target_url: None,
        };
        assert!(!green_ci(&[], &[]));
        assert!(!green_ci(std::slice::from_ref(&run), &[]));
        assert!(green_ci(
            std::slice::from_ref(&run),
            std::slice::from_ref(&status),
        ));
        run.conclusion = Some("success".into());
        assert!(green_ci(std::slice::from_ref(&run), &[]));
        status.state = "failure".into();
        assert!(!green_ci(
            std::slice::from_ref(&run),
            std::slice::from_ref(&status),
        ));
        run.status = "in_progress".into();
        assert!(!green_ci(&[run], &[]));
    }

    #[test]
    fn required_checks_count_only_from_github_actions() {
        let required = |app: Option<u64>| CheckRun {
            name: REQUIRED_CHECKS.into(),
            head_sha: "a".repeat(40),
            status: "completed".into(),
            conclusion: Some("success".into()),
            app: app.map(|id| crate::github::CheckApp { id, slug: None }),
            id: Some(1),
            details_url: None,
        };
        assert!(green_ci(&[required(Some(GITHUB_ACTIONS_APP_ID))], &[]));
        assert!(!green_ci(&[required(Some(42))], &[]));
        assert!(!green_ci(&[required(None)], &[]));
        assert!(!green_ci(
            &[required(Some(GITHUB_ACTIONS_APP_ID)), required(Some(42))],
            &[]
        ));
    }
}
