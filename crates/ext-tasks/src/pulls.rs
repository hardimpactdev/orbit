//! Tasks' reactions to its pull requests on GitHub (`task/publish-and-merge`): one level-triggered reconciliation of each
//! task pull request ([`reactive`]), trusted reviewer feedback and red CI rounds ([`red_ci`]), the failures and holds
//! it remembers between reads ([`state`]), whose each red check is ([`attribution`], [`route`]) with the one rerun of what
//! is not the task's ([`retry`]), the shared repairs of a red base branch ([`repairs`]) and queue admission.
//!
//! Queue admission also follows the [`TaskMergePolicy`]: the Project's `auto_merge` and its declared dependency groups.

use std::collections::BTreeSet;
use std::sync::{Arc, OnceLock};

use axum::http::StatusCode;
use futures::{TryFutureExt as _, future::BoxFuture};
use orbit_extension::{
    GitHubQueueAccess, Host, HostLock, HostResult, OperationFacts, Refusal,
    task_merge::{
        EvictedCheck, Eviction, LivePullRequest, MergeEvent, MergedPullRequest, PullRequestState,
        TaskMergePolicy, TaskMergeQueue, TaskReviews, is_orbit,
    },
};
use orbit_proto::instance_check::Commit;

use crate::github::{
    BranchRules, CheckRun, CommitStatus, DraftOrigin, DraftState, Error, PullRequest, QueueError,
    QueueState, Refresh, RepositoryClient, RequiredCheck, Ruleset,
};

mod attribution;
mod eviction;
mod orbit;
mod reactive;
mod red_ci;
mod repairs;
mod retry;
mod route;
pub(crate) mod state;

#[cfg(test)]
pub(crate) use reactive::RECORDED;
pub(crate) use red_ci::TrustedReviewers;
pub(crate) use repairs::MAIN_RED;
pub(crate) use retry::note as repeat_note;
pub(crate) use route::{asked, blocked, leave_queue};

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
    /// Returns a refusal when the Hub services or the Project list cannot be read.
    pub async fn reconcile_tick(self) -> HostResult<()> {
        reactive::reconcile_tick().await
    }

    /// Ends the shared repairs whose task finished while the Hub was down or Tasks was off.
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
    fn restore_draft(
        &self,
        task: i64,
        previous: orbit_extension::TaskPullRequest,
        next: Commit,
    ) -> BoxFuture<'_, HostResult<()>> {
        Box::pin(async move {
            let (host, _) = services().await?;
            restore_draft(&*host, task, &previous, &next).await
        })
    }

    fn github_event(&self, project: i64, event: MergeEvent) -> BoxFuture<'_, HostResult<usize>> {
        Box::pin(async move {
            match event {
                MergeEvent::Feedback { number, feedback } => {
                    red_ci::handle(project, number, feedback)
                        .await
                        .map(usize::from)
                }
                event => Box::pin(reactive::github_event(project, event)).await,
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
            // Only open pull requests (ready or draft) count: a closed pull request is neither open nor merged here.
            let open = matches!(
                state(&pull)?,
                PullRequestState::Open | PullRequestState::Draft
            );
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
            withdraw(&repository, &pull, &head).await
        })
    }

    fn cancellable_pull_request(
        &self,
        project: i64,
        number: u64,
    ) -> BoxFuture<'_, HostResult<PullRequestState>> {
        Box::pin(async move {
            Ok(match cancellable(project, number).await? {
                Cancellable::Open(open) => {
                    if open.1.draft {
                        PullRequestState::Draft
                    } else {
                        PullRequestState::Open
                    }
                }
                Cancellable::Ended(ended) => ended,
            })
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

/// What `task:cancel` finds of the task's pull request.
enum Cancellable {
    Open(Box<(Repository, PullRequest)>),
    /// Merged, closed, or one Orbit can never close.
    Ended(PullRequestState),
}

/// Logs that Orbit can never close a task's pull request, and answers it as closed: the cancel goes on without it.
fn never_closed(project: i64, number: u64, reason: &str) -> PullRequestState {
    tracing::warn!(
        project,
        number,
        reason,
        "Orbit cannot close the task pull request; cancelling without it"
    );
    PullRequestState::ClosedUnmerged
}

/// Reads the pull request for `task:cancel`. One that Orbit can never close (no GitHub connection, gone, outside the
/// Project's repository or not opened by the Orbit GitHub App) is logged and answered as closed, so a task is never left
/// uncancellable. A failure that may pass (GitHub unreachable, `5xx`, rate limits, a failed token mint) refuses with
/// `github.unavailable`, so the caller changes nothing.
async fn cancellable(project: i64, number: u64) -> HostResult<Cancellable> {
    let (host, _) = services().await?;
    let permanent = |reason| Ok(Cancellable::Ended(never_closed(project, number, reason)));
    let unavailable = |_| crate::conflict::github_unavailable();
    let repository = match connected_repository(&*host, project).await {
        Ok(repository) => repository,
        Err(refusal) if refusal.status >= 500 => return Err(crate::conflict::github_unavailable()),
        Err(refusal) => return permanent(refusal.code),
    };
    let pull = match repository.github.pull_request(number).await {
        Ok(pull) => pull,
        Err(Error::Http(StatusCode::NOT_FOUND | StatusCode::GONE)) => {
            return permanent("not_found");
        }
        Err(_) => return Err(crate::conflict::github_unavailable()),
    };
    if !same_repository(&pull, &repository.name) {
        return permanent(outside_task().code);
    }
    match repository.author(&pull).await {
        Ok(Author::App) => {}
        Ok(_) => return permanent(outside_author().code),
        Err(_) => return Err(crate::conflict::github_unavailable()),
    }
    Ok(match state(&pull).map_err(unavailable)? {
        PullRequestState::Open | PullRequestState::Draft => {
            Cancellable::Open(Box::new((repository, pull)))
        }
        ended => Cancellable::Ended(ended),
    })
}

/// `task:cancel`'s close of the task's pull request (`task/cancel`), read live first ([`cancellable`]): takes it out of the
/// merge queue when it is queued, then closes it. A merged pull request is never closed and answers its merge; one already
/// closed needs nothing.
async fn close(project: i64, number: u64) -> HostResult<PullRequestState> {
    let (repository, pull) = match cancellable(project, number).await? {
        Cancellable::Open(open) => *open,
        Cancellable::Ended(ended) => return Ok(ended),
    };
    let head = Commit::parse(&pull.head.sha).ok_or_else(crate::conflict::github_unavailable)?;
    if queue_state(&repository, &pull, &head)
        .await
        .map_err(|_| crate::conflict::github_unavailable())?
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
        Err(Error::Http(StatusCode::UNPROCESSABLE_ENTITY)) => {
            match cancellable(project, number).await? {
                Cancellable::Open(..) => Err(crate::conflict::github_unavailable()),
                Cancellable::Ended(ended) => Ok(ended),
            }
        }
        Err(Error::Http(StatusCode::NOT_FOUND | StatusCode::GONE)) => {
            Ok(never_closed(project, number, "not_found"))
        }
        Err(_) => Err(crate::conflict::github_unavailable()),
    }
}

/// Whether GitHub shows `pull` open (ready), draft, closed unmerged or merged. Only GitHub's own `merged` answer is a
/// merge; a closed pull request without it is closed unmerged. A merged answer without its time is no answer.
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
    Ok(if pull.state != "open" {
        PullRequestState::ClosedUnmerged
    } else if pull.draft {
        PullRequestState::Draft
    } else {
        PullRequestState::Open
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
    let result = admit(host, reviews, task, &repository, &pull).await;
    match &result {
        Ok(()) => {
            reviews.set_admission_refusal(task, None).await?;
            clear_merge_refused(task).await?;
        }
        Err(refusal) if refusal.code == orbit::UNREAD => {
            orbit::show_unread(reviews, &repository, task, &pull).await?;
        }
        Err(refusal) if is_permanent_merge_refusal_code(refusal.code) => {
            reviews
                .set_admission_refusal(task, Some(refusal.code.to_owned()))
                .await?;
            if let Some(head) = Commit::parse(&pull.head.sha) {
                flag_merge_refused(task, &repository.name, pull.number, &head, refusal).await?;
            }
        }
        Err(_) => {}
    }
    result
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
    let mut github = RepositoryClient::new(&api, &name, token.expose())
        .map_err(github_error)?
        .with_caller("ext_tasks.pulls")
        .with_priority(orbit_github_api::Priority::Critical)
        .with_refresh(Refresh::new(move || Box::pin(refreshed_access(project))));
    if let Some(shared) = host.github_api() {
        github = github.with_github_api(shared);
    }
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
        let bot = self.app_bot_id().await?;
        Ok(if bot == pull.user.id {
            Author::App
        } else {
            Author::Other
        })
    }

    /// The Project's GitHub App bot account ID, cached per connection.
    async fn app_bot_id(&self) -> HostResult<u64> {
        if let Some(&bot) = self.bot.get() {
            return Ok(bot);
        }
        let bot = self
            .github
            .app_bot(&self.app_slug)
            .await
            .map_err(github_error)?;
        Ok(*self.bot.get_or_init(|| bot.id))
    }

    /// Whether an open, App-authored draft pull request is owned by Orbit's App bot rather than converted to draft
    /// by a person or another actor on GitHub.
    pub(super) async fn bot_owned_draft(&self, pull: &PullRequest) -> HostResult<bool> {
        if !pull.draft || self.author(pull).await? != Author::App {
            return Ok(false);
        }
        let bot_id = self.app_bot_id().await?;
        match self.github.draft_origin(pull).await.map_err(github_error)? {
            DraftOrigin::ConvertedByBot(id) => Ok(id == bot_id),
            DraftOrigin::OpenedAsDraft => Ok(true),
            DraftOrigin::External | DraftOrigin::Ready => Ok(false),
        }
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
    let head = admissible(host, reviews, task, repository, pull, Ok(None)).await?;
    match admission_queue(host, repository, pull, &head).await? {
        QueueState::Queued => Ok(()),
        QueueState::Unavailable => {
            check_direct_merge_base(host, repository.project, pull).await?;
            direct_merge(host, repository, pull, &head).await
        }
        QueueState::Available => {
            // A task of a dependency group never gets here ([`single`]).
            let gate = orbit::Gate::Task {
                reviews,
                task,
                group: &[],
            };
            enqueue(host, repository, pull, head, gate).await
        }
    }
}

async fn restore_draft(
    host: &dyn Host,
    task: i64,
    previous: &orbit_extension::TaskPullRequest,
    next: &Commit,
) -> HostResult<()> {
    let branch = crate::merge::Reviews
        .branch(host, task)
        .await?
        .ok_or_else(outside_task)?;
    let repository = connected_repository(host, branch.project).await?;
    let pull = repository.pull(previous.number).await?;
    check_direct_merge_base(host, branch.project, &pull).await?;
    if pull.state != "open"
        || pull.merged
        || pull.head.name != branch.name
        || (pull.head.sha != previous.commit.as_str() && pull.head.sha != next.as_str())
    {
        return Err(outside_task());
    }
    change_draft(&repository, &pull, DraftState::Draft)
        .await
        .map(drop)
}

async fn change_draft(
    repository: &Repository,
    pull: &PullRequest,
    target: DraftState,
) -> HostResult<PullRequest> {
    let draft = target == DraftState::Draft;
    if pull.draft == draft {
        return Ok(pull.clone());
    }
    repository
        .github
        .set_draft(pull, target)
        .await
        .map_err(github_error)?;
    let after = repository.pull(pull.number).await?;
    if after.state != "open"
        || after.merged
        || after.head != pull.head
        || after.base.name != pull.base.name
        || after.node_id != pull.node_id
        || after.draft != draft
    {
        return Err(outside_task());
    }
    Ok(after)
}

/// Whether an objective of `task`, as it is now, needs verified GitHub Actions results. What a draft or a carried approval
/// recorded about it can be spent already.
async fn needs_hosted_ci(task: i64) -> HostResult<bool> {
    Ok(crate::tasks::find(task)
        .await?
        .objectives
        .as_deref()
        .is_some_and(crate::objective::needs_hosted_ci))
}

/// Manual, automatic and dependency admission use the same review, holds and CI for the live head. `cached` is the CI the
/// caller read, or why it could not: that is the answer once every check before CI passed.
async fn admissible(
    host: &dyn Host,
    reviews: &dyn TaskReviews,
    task: i64,
    repository: &Repository,
    pull: &PullRequest,
    cached: Result<Option<&Ci>, &Refusal>,
) -> HostResult<Commit> {
    if pull.state != "open" || pull.draft || pull.merged {
        return Err(not_ready());
    }
    let gate = if orbit::protects(host, repository).await? {
        orbit::target(host, repository, pull).await?;
        CiGate::Orbit
    } else if needs_hosted_ci(task).await? {
        CiGate::Required
    } else {
        CiGate::AllowNoChecks
    };
    eligible_with(reviews, task, repository, pull, cached, gate).await
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CiGate {
    Required,
    /// [`Self::Required`], under rules of the base branch that [`orbit::policy`] accepts.
    Orbit,
    /// [`Self::Required`], or a head that never gets a check ([`Ci::no_checks`]). Only for a task whose objectives need no
    /// hosted CI.
    AllowNoChecks,
}

async fn eligible_with(
    reviews: &dyn TaskReviews,
    task: i64,
    repository: &Repository,
    pull: &PullRequest,
    cached: Result<Option<&Ci>, &Refusal>,
    ci_gate: CiGate,
) -> HostResult<Commit> {
    let head = Commit::parse(&pull.head.sha).ok_or_else(|| github_error(Error::Response))?;
    if !reviews.approved(task, &head).await? {
        return Err(Refusal::conflict(
            "tasks.pr_merge.review_required",
            "The task has no approved review receipt for the pull request head.",
        ));
    }
    let carried = crate::workflow::carry::binding(task, &head).await?;
    // The proof compared the head with one branch. Against another one it can hold anything.
    if carried
        .as_ref()
        .is_some_and(|carried| carried.target_branch != pull.base.name)
    {
        return Err(Refusal::conflict(
            "tasks.pr_merge.review_required",
            "The approval was carried for another base branch than the pull request targets now.",
        ));
    }
    let hosted = carried.is_some_and(|carried| carried.hosted_pending);
    let recorded = state::read(repository.project, pull.number).await?;
    let hold = if ci_gate == CiGate::Orbit {
        recorded.settled_hold(&head)
    } else {
        recorded.hold(&head)
    };
    if let Some(hold) = hold {
        return Err(hold);
    }
    if pull.mergeable == Some(false) {
        return Err(conflicted(pull.number));
    }
    // A failed policy read must still be shown alongside an existing base hold.
    if cached.is_ok()
        && reviews.admission_refusal(task).await?.as_deref() == Some(repairs::MAIN_RED)
        && repairs::waiting(task, repository, &pull.base.name).await?
    {
        return Err(Refusal::conflict(
            repairs::MAIN_RED,
            "The checks holding this pull request have not all passed on the base branch.",
        ));
    }
    let read;
    let ci = match cached {
        Err(unread) => return Err(unread.clone()),
        Ok(Some(ci)) if ci.head == head && ci.base == pull.base.name => ci,
        Ok(_) => {
            read = Ci::read(repository, &pull.base.name, head.clone()).await?;
            &read
        }
    };
    // This task's own read, also when another task's delivery or a person asked for it.
    orbit::policy_read(reviews, repository, task).await?;
    if ci_gate == CiGate::Orbit {
        orbit::policy(ci)?;
    }
    if !ci.green && (ci_gate != CiGate::AllowNoChecks || hosted || !ci.no_checks()) {
        return Err(ci_not_green());
    }
    if hosted {
        verify_hosted(
            task,
            repository,
            pull.base.repo.as_ref().map(|repo| repo.id),
            ci,
        )
        .await?;
    }
    // A previous approval of a different revision must never admit a head
    // that moved independently of this task's publication.
    if reviews
        .merge_target(task)
        .await?
        .and_then(|target| target.pull_request)
        .is_some_and(|pr| pr.number != pull.number || pr.commit != head)
    {
        return Err(Refusal::conflict(
            "tasks.pr_merge.review_required",
            "The approved revision is not the task's current publication.",
        ));
    }
    // Only this exact approved, green publication can end the hold of a repeated failure, and only with its repair
    // documented. A head without any check proves no repair, so the hold stays.
    let repeated = retry::Pull {
        project: repository.project,
        number: pull.number,
    };
    if ci.green {
        retry::repaired(repeated, task, &head).await?;
    }
    if let Some(hold) = retry::hold(repeated).await? {
        return Err(hold);
    }
    Ok(head)
}

/// Verifies the GitHub Actions jobs behind the settled `ci` of a head, green or red, against their latest attempts, for an
/// objective that needs hosted CI. It records them for a carried head and answers their results. No reviewer sees these, so
/// a commit status or another App's check never stands in for them, and neither does a head without any check.
async fn verify_hosted(
    task: i64,
    repository: &Repository,
    repository_id: Option<u64>,
    ci: &Ci,
) -> HostResult<String> {
    let id = repository_id.ok_or_else(outside_task)?;
    let (host, _) = resolve_services().await?;
    let evidence = host
        .github_review_evidence(repository.project, id, ci.head.clone(), ci.action_checks()?)
        .await?;
    if evidence.trim().is_empty() {
        return Err(ci_not_green());
    }
    let outcome = if ci.green {
        crate::workflow::CiOutcome::Green
    } else {
        crate::workflow::CiOutcome::Red
    };
    crate::workflow::carry::hosted_verified(task, &ci.head, outcome).await?;
    Ok(evidence)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CiScope {
    Required,
    All,
    /// Orbit's existing safeguard when GitHub has no required contexts.
    AllWithAggregate,
}

/// The checks that gate this head against this base, shared by admission, review and repairs.
struct Ci {
    head: Commit,
    base: String,
    scope: CiScope,
    green: bool,
    runs: Vec<CheckRun>,
    statuses: Vec<CommitStatus>,
    /// Explain a failed required workflow without adding jobs to the gate or review evidence.
    failed_siblings: Vec<CheckRun>,
    /// Every check run GitHub reported, also those the base branch does not require. Admission ignores this field.
    reported: Vec<CheckRun>,
    /// Completed non-infrastructure failures across the head, preserved even while a required
    /// aggregate check is still pending. Admission ignores this field.
    early_failures: Vec<CheckRun>,
    /// The contexts the base branch requires; empty when every check is.
    required: Vec<RequiredCheck>,
    /// The base branch's rules, `None` when GitHub does not show them. Only [`orbit::policy`] needs to know which.
    ruleset: Option<Ruleset>,
    /// The workflow runs that report one of them so far.
    required_runs: BTreeSet<u64>,
    /// Whether it is proven that nothing reports a check on this head: the base branch's rules wait for no result and the
    /// head has no workflow file. `false` while that is unknown or was not asked, as beside any reported check.
    nothing_reports: bool,
}

impl Ci {
    /// Whether the base branch has no required checks (outside Orbit's aggregate-gated repo)
    /// and GitHub reports zero check runs and zero commit statuses for this head.
    fn unreported(&self) -> bool {
        self.scope == CiScope::All && self.runs.is_empty() && self.statuses.is_empty()
    }

    /// Whether this head has no check and never gets one, so waiting for CI would never end.
    fn no_checks(&self) -> bool {
        self.unreported() && self.nothing_reports
    }

    /// Whether the base branch requires this very check from the App that reports it.
    fn requires(&self, check: &red_ci::Failing<'_>) -> bool {
        self.required.is_empty()
            || self
                .required
                .iter()
                .any(|required| required.matches(check.name, check.app))
    }

    /// Whether a required summary needs job `name` of `attempt`, as the workflow's planner says; `None` when nothing
    /// says so.
    fn feeds(&self, attempt: &orbit_extension::ci::FailedAttempt, name: &str) -> Option<bool> {
        if !self.required_runs.is_empty() && !self.required_runs.contains(&attempt.run) {
            return Some(false);
        }
        let scope = attempt.scope.as_ref()?;
        let sums_up = self
            .required
            .iter()
            .any(|required| required.matches(&scope.aggregate, Some(GITHUB_ACTIONS_APP_ID)));
        sums_up.then(|| {
            scope
                .contributors
                .iter()
                .any(|job| attribution::names(job, name))
        })
    }

    /// Whether this read only looks red because a required GitHub Actions summary (such as
    /// `Required checks`) still reports an earlier failed attempt while a job in the same workflow
    /// run is queued or running again and no concrete failed sibling remains.
    pub(super) fn rerunning_aggregate(&self) -> bool {
        if self.green
            || self
                .statuses
                .iter()
                .any(|status| matches!(status.state.as_str(), "failure" | "error"))
            || self
                .failed_siblings
                .iter()
                .any(|run| !repairs::summary_aggregate(&run.name))
        {
            return false;
        }
        let mut failed_workflows = BTreeSet::new();
        for run in &self.runs {
            if !run.failed() {
                continue;
            }
            if !repairs::summary_aggregate(&run.name)
                || run.app.as_ref().map(|app| app.id) != Some(GITHUB_ACTIONS_APP_ID)
            {
                return false;
            }
            let Some(workflow) = run.workflow_run() else {
                return false;
            };
            failed_workflows.insert(workflow);
        }
        !failed_workflows.is_empty()
            && failed_workflows.iter().all(|&workflow| {
                self.reported.iter().any(|run| {
                    run.status != "completed"
                        && run.app.as_ref().map(|app| app.id) == Some(GITHUB_ACTIONS_APP_ID)
                        && run.workflow_run() == Some(workflow)
                })
            })
    }

    fn settled(&self) -> bool {
        if self.green {
            return true;
        }
        if self.rerunning_aggregate() {
            return false;
        }
        let mut required = self.scope == CiScope::AllWithAggregate;
        let mut aggregate = false;
        for run in &self.runs {
            if run.status != "completed" || run.conclusion.is_none() {
                return false;
            }
            if run.name == REQUIRED_CHECKS {
                if run.app.as_ref().map(|a| a.id) != Some(GITHUB_ACTIONS_APP_ID) {
                    return false;
                }
                aggregate = true;
            }
        }
        for status in &self.statuses {
            if !matches!(status.state.as_str(), "success" | "failure" | "error") {
                return false;
            }
            required |= status.context == REQUIRED_CHECKS;
        }
        (!required || aggregate) && self.failure().is_some()
    }

    /// The attempts that were red on this destroyed merge `group`, as the repair's brief lists them. When none finished
    /// red, as in a timeout, those that had not finished.
    fn eviction(&self, group: &Commit) -> Eviction {
        let attempts = |red: fn(&CheckRun) -> bool| {
            self.runs
                .iter()
                .chain(&self.failed_siblings)
                .filter(move |run| red(run))
                .map(|run| {
                    Some(EvictedCheck {
                        name: run.name.clone(),
                        app: run.app.as_ref().map(|app| app.id),
                        run: run.workflow_run(),
                        id: Some(run.id?),
                    })
                })
        };
        let statuses = self
            .statuses
            .iter()
            .filter(|status| matches!(status.state.as_str(), "failure" | "error"))
            .map(|status| {
                Some(EvictedCheck {
                    name: status.context.clone(),
                    app: None,
                    run: None,
                    id: None,
                })
            });
        let red = attempts(CheckRun::failed)
            .chain(statuses)
            .collect::<Option<Vec<_>>>()
            .and_then(|red| {
                if red.is_empty() {
                    attempts(|run| run.status != "completed").collect()
                } else {
                    Some(red)
                }
            })
            .filter(|red: &Vec<_>| !red.is_empty());
        match red {
            Some(checks) => Eviction {
                group: Some(group.clone()),
                checks,
            },
            None => Eviction::default(),
        }
    }

    /// Whether this read of the merge group is green because a newer attempt of each of `checks` succeeded. Jobs the base
    /// branch does not require are looked up among all the checks GitHub reported.
    fn repairs(&self, checks: &[EvictedCheck]) -> bool {
        let passed = |run: &CheckRun| run.conclusion.as_deref() == Some("success");
        self.green
            && !checks.is_empty()
            && checks.iter().all(|red| match red.id {
                Some(id) => {
                    let mut attempts = self.reported.iter().filter(|run| {
                        run.name == red.name
                            && run.app.as_ref().map(|app| app.id) == red.app
                            && run.workflow_run() == red.run
                    });
                    attempts.clone().all(passed)
                        && attempts.any(|run| run.id.is_some_and(|newer| newer > id))
                }
                None => self
                    .statuses
                    .iter()
                    .any(|status| status.context == red.name),
            })
    }

    fn action_checks(&self) -> HostResult<Vec<orbit_extension::ActionCheck>> {
        let mut checks = Vec::new();
        for run in &self.runs {
            if run.app.as_ref().map(|a| a.id) != Some(GITHUB_ACTIONS_APP_ID) {
                continue;
            }
            checks.push(orbit_extension::ActionCheck {
                required: self.scope == CiScope::Required,
                run: run.workflow_run().ok_or_else(ci_not_green)?,
                job: run.job().ok_or_else(ci_not_green)?,
                conclusion: run.conclusion.clone().ok_or_else(ci_not_green)?,
            });
        }
        if checks.is_empty() {
            return Err(ci_not_green());
        }
        Ok(checks)
    }

    async fn read(repository: &Repository, base: &str, head: Commit) -> HostResult<Self> {
        let github = &repository.github;
        let unread = |error| orbit::unread(repository, base, error);
        let (runs, statuses, rules, protection) = futures::try_join!(
            github.check_runs(head.as_str()).map_err(github_error),
            github.commit_statuses(head.as_str()).map_err(github_error),
            github.ruleset(base).map_err(unread),
            github.protection_checks(base).map_err(unread),
        )?;
        // Classic protection was read too, or this read failed. A plan without rulesets has no other rules.
        let (ruleset, awaits_nothing) = match rules {
            BranchRules::Known(rules) => {
                let awaits_nothing = !rules.other_results;
                (Some(rules), awaits_nothing)
            }
            BranchRules::UnavailableByPlan => (None, true),
            BranchRules::Unread => (None, false),
        };
        let mut required = ruleset
            .as_ref()
            .map_or_else(Vec::new, |rules| rules.checks.clone());
        required.extend(protection);
        let mut ci = Self {
            ruleset,
            ..Self::from_checks(&repository.name, base, head, runs, statuses, &required)
        };
        if awaits_nothing && ci.unreported() {
            ci.nothing_reports = match github.has_workflows(ci.head.as_str()).await {
                Ok(found) => !found,
                // The checks were read, so the head only goes on waiting for CI. The next read asks again.
                Err(error) => {
                    tracing::warn!(
                        project = repository.project,
                        head = ci.head.as_str(),
                        %error,
                        "Could not read whether the head has workflows"
                    );
                    false
                }
            };
        }
        Ok(ci)
    }

    fn from_checks(
        repository: &str,
        base: &str,
        head: Commit,
        mut runs: Vec<CheckRun>,
        mut statuses: Vec<CommitStatus>,
        required: &[RequiredCheck],
    ) -> Self {
        let early_failures: Vec<CheckRun> = runs
            .iter()
            .filter(|run| {
                run.status == "completed"
                    && !matches!(
                        run.conclusion.as_deref(),
                        Some(
                            "success"
                                | "neutral"
                                | "skipped"
                                | "cancelled"
                                | "timed_out"
                                | "startup_failure"
                                | "stale"
                        )
                    )
            })
            .cloned()
            .collect();
        let reported = runs.clone();
        let mut failed_siblings = Vec::<CheckRun>::new();
        let required_runs = runs
            .iter()
            .filter(|run| {
                let app = run.app.as_ref().map(|app| app.id);
                required.iter().any(|check| check.matches(&run.name, app))
            })
            .filter_map(CheckRun::workflow_run)
            .collect();
        let scope = match required {
            [] if is_orbit(repository) => CiScope::AllWithAggregate,
            [] => CiScope::All,
            _ => {
                let matches_run = |check: &RequiredCheck, run: &CheckRun| {
                    check.matches(&run.name, run.app.as_ref().map(|app| app.id))
                };
                // Only completed failures can explain a required run. A pending sibling
                // must never delay settlement, even in the same workflow.
                failed_siblings = runs
                    .extract_if(.., |run| {
                        !required.iter().any(|check| matches_run(check, run))
                    })
                    .filter(CheckRun::failed)
                    .collect();
                statuses.retain(|status| {
                    required
                        .iter()
                        .any(|check| check.matches(&status.context, None))
                });
                // A workflow may not have posted its first result yet. Never admit or repair a partial set.
                if required.iter().any(|check| {
                    !runs.iter().any(|run| matches_run(check, run))
                        && !statuses
                            .iter()
                            .any(|status| check.matches(&status.context, None))
                }) {
                    runs.clear();
                    statuses.clear();
                    failed_siblings.clear();
                } else if !failed_siblings.is_empty() {
                    let failed_workflows: BTreeSet<_> = runs
                        .iter()
                        // Only a summary fails because of its siblings.
                        .filter(|run| run.failed() && repairs::aggregate(&run.name))
                        .filter_map(CheckRun::workflow_run)
                        .collect();
                    failed_siblings.retain(|run| {
                        run.workflow_run()
                            .is_some_and(|id| failed_workflows.contains(&id))
                    });
                }
                CiScope::Required
            }
        };
        Self {
            head,
            base: base.to_owned(),
            scope,
            green: green_ci(scope, &runs, &statuses),
            runs,
            statuses,
            failed_siblings,
            reported,
            early_failures,
            required: required.to_vec(),
            ruleset: None,
            required_runs,
            nothing_reports: false,
        }
    }
}

/// The merge queue state of `pull` at `head`: queued, admissible to its base branch's queue, or without a queue.
pub(super) async fn queue_state(
    repository: &Repository,
    pull: &PullRequest,
    head: &Commit,
) -> HostResult<QueueState> {
    repository
        .github
        .queue_state_detailed(&pull.node_id, head.as_str())
        .await
        .map_err(|failure| mutation_error("queue_state", failure))
}

/// [`queue_state`] for an admission. [`orbit::queue`] answers for Orbit's own repository, never without a queue.
async fn admission_queue(
    host: &dyn Host,
    repository: &Repository,
    pull: &PullRequest,
    head: &Commit,
) -> HostResult<QueueState> {
    if orbit::protects(host, repository).await? {
        orbit::queue(repository, pull, head).await
    } else {
        queue_state(repository, pull, head).await
    }
}

/// Takes the pull request out of GitHub's merge queue, if it is queued on `head`.
async fn withdraw(repository: &Repository, pull: &PullRequest, head: &Commit) -> HostResult<()> {
    if queue_state(repository, pull, head).await? == QueueState::Queued {
        repository
            .github
            .dequeue_detailed(&pull.node_id)
            .await
            .map_err(|failure| mutation_error("dequeue", failure))?;
    }
    Ok(())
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
    if orbit::protects(host, repository).await? {
        return Err(orbit::never_direct());
    }
    if pull.mergeable != Some(true) {
        return Err(Refusal::conflict(
            "tasks.pr_merge.mergeability_unknown",
            "GitHub has not confirmed that the pull request can be merged.",
        ));
    }
    auto_merge_enabled(host, repository.project).await?;
    let _state_lock = host
        .lock(
            TASKS,
            &reactive::state_lock(repository.project, pull.number),
        )
        .await?;
    reactive::unheld(repository, pull.number, head).await?;
    match repository
        .github
        .squash_merge(pull.number, head.as_str())
        .await
    {
        Ok(()) => Ok(()),
        // A 409 means the expected head changed; 408 and 429 (including local rate-limit shedding)
        // are transient and should retry rather than permanently holding the head.
        Err(Error::Http(status)) if is_permanent_direct_merge_status(status) => {
            state::record_dequeue(
                repository.project,
                pull.number,
                head,
                Some(state::DIRECT_MERGE_REFUSED),
            )
            .await?;
            let details = mutation_details("direct_merge", &QueueError::from(Error::Http(status)));
            Err(state::direct_merge_refused(head, Some(details)))
        }
        Err(error) => Err(mutation_error("direct_merge", error)),
    }
}

/// Transient GraphQL `UNPROCESSABLE` messages that can clear on a later retry without human action.
const TRANSIENT_UNPROCESSABLE: [&str; 13] = [
    "checks pending",
    "status check",
    "expected head",
    "head branch was modified",
    "already in the merge queue",
    "already queued",
    "not mergeable",
    "mergeability",
    "temporarily",
    "try again",
    "in progress",
    "is pending",
    "are pending",
];

/// Whether a GraphQL `enqueuePullRequest` error is a permanent refusal (permission, workflow
/// scope, branch/repository rule) rather than a transient race or outage that should retry.
pub(super) fn is_permanent_enqueue_refusal(failure: &QueueError) -> bool {
    if failure.error != Error::GraphQl {
        return false;
    }
    match failure.kind.as_deref() {
        Some(kind) if kind.eq_ignore_ascii_case("FORBIDDEN") => true,
        Some(kind) if kind.eq_ignore_ascii_case("UNPROCESSABLE") => {
            let Some(message) = failure
                .message
                .as_deref()
                .map(str::trim)
                .filter(|msg| !msg.is_empty())
            else {
                return false;
            };
            let lower = message.to_ascii_lowercase();
            !TRANSIENT_UNPROCESSABLE
                .iter()
                .any(|transient| lower.contains(transient))
        }
        _ => false,
    }
}

/// Whether an HTTP status from GitHub's direct merge endpoint is a permanent refusal rather than a
/// transient timeout (`408`), head conflict (`409`), rate limit (`429`), or server error (`5xx`).
pub(super) fn is_permanent_direct_merge_status(status: StatusCode) -> bool {
    status.is_client_error()
        && !matches!(
            status,
            StatusCode::REQUEST_TIMEOUT | StatusCode::CONFLICT | StatusCode::TOO_MANY_REQUESTS
        )
}

/// Whether `code` is a permanent GitHub merge or merge-queue refusal that should flag `needs_attention`.
pub(super) fn is_permanent_merge_refusal_code(code: &str) -> bool {
    matches!(
        code,
        "tasks.pr_merge.enqueue_refused" | "tasks.pr_merge.direct_merge_refused"
    )
}

/// Formats an actionable attention message for a permanent GitHub merge or merge-queue refusal,
/// carrying the bounded, redacted GitHub error reason when available.
pub(super) fn merge_refusal_attention_message(
    repository: &str,
    number: u64,
    head: &Commit,
    refusal: &Refusal,
) -> String {
    let details = refusal.details.as_ref();
    if refusal.code == "tasks.pr_merge.enqueue_refused" {
        let reason = details
            .and_then(|d| d.get("graphql_message"))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let kind = details
            .and_then(|d| d.get("graphql_type"))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        match (reason, kind) {
            (Some(reason), _) => format!(
                "GitHub refused to enqueue pull request #{number} ({repository}, head {}): {reason}. Fix the repository or GitHub App permission, then push a new commit, reopen the pull request, or merge it manually.",
                head.as_str()
            ),
            (None, Some(kind)) => format!(
                "GitHub refused to enqueue pull request #{number} ({repository}, head {}) ({kind}). Fix the repository or GitHub App permission, then push a new commit, reopen the pull request, or merge it manually.",
                head.as_str()
            ),
            (None, None) => format!(
                "GitHub refused to enqueue pull request #{number} ({repository}, head {}). Fix the repository or GitHub App permission, then push a new commit, reopen the pull request, or merge it manually.",
                head.as_str()
            ),
        }
    } else {
        let status = details
            .and_then(|d| d.get("status"))
            .and_then(serde_json::Value::as_u64);
        match status {
            Some(status) => format!(
                "GitHub refused to merge pull request #{number} ({repository}, head {}) (HTTP {status}). Check branch rules or GitHub App permissions, then push a new commit, reopen the pull request, or merge it manually.",
                head.as_str()
            ),
            None => format!(
                "GitHub refused to merge pull request #{number} ({repository}, head {}). Check branch rules or GitHub App permissions, then push a new commit, reopen the pull request, or merge it manually.",
                head.as_str()
            ),
        }
    }
}

/// Records `AttentionReason::MergeRefused` on `task` when GitHub permanently refused to merge
/// or enqueue its pull request, preserving any unrelated existing attention flag.
pub(super) async fn flag_merge_refused(
    task: i64,
    repository: &str,
    number: u64,
    head: &Commit,
    refusal: &Refusal,
) -> HostResult<()> {
    let existing = crate::tasks::find(task).await?;
    if let Some(attention) = existing.hold() {
        if attention.reason != crate::model::AttentionReason::MergeRefused {
            return Ok(());
        }
        // Keep the existing detailed GitHub refusal message when a repeat hit comes from the stored hold.
        if refusal.details.is_none() {
            return Ok(());
        }
    }
    let message = merge_refusal_attention_message(repository, number, head, refusal);
    crate::flag_attention(
        task,
        crate::model::AttentionReason::MergeRefused,
        Some(&message),
    )
    .await?;
    crate::park::schedule(task).await;
    Ok(())
}

/// Clears `AttentionReason::MergeRefused` on `task` once its hold clears or admission succeeds.
pub(super) async fn clear_merge_refused(task: i64) -> HostResult<()> {
    if crate::tasks::find(task)
        .await?
        .attention
        .as_ref()
        .is_some_and(|attention| attention.reason == crate::model::AttentionReason::MergeRefused)
    {
        crate::clear_attention(task).await?;
    }
    Ok(())
}

/// The only queue request. For Orbit's own repository [`orbit::confirm`] decides `gate` again on live reads first.
async fn enqueue(
    host: &dyn Host,
    repository: &Repository,
    pull: &PullRequest,
    head: Commit,
    gate: orbit::Gate<'_>,
) -> HostResult<()> {
    if pull.mergeable == Some(false) {
        return Err(conflicted(pull.number));
    }
    auto_merge_enabled(host, repository.project).await?;
    let guarded = orbit::protects(host, repository).await?;
    let _state_lock = if guarded {
        let (entry, state_lock) = orbit::confirm(host, repository, pull, &head, gate).await?;
        match entry {
            eviction::Entry::Queued => return Ok(()),
            eviction::Entry::Open(ticket) => {
                ticket.claim(repository.project, pull.number, &head).await?;
            }
        }
        state_lock
    } else {
        let state_lock = host
            .lock(
                TASKS,
                &reactive::state_lock(repository.project, pull.number),
            )
            .await?;
        reactive::unheld(repository, pull.number, &head).await?;
        state_lock
    };
    // GitHub checks the expected head as part of the mutation, including pushes after the REST reads.
    // `_state_lock` stays held across the mutation and post-mutation state update so a concurrent
    // dequeue webhook cannot record a hold between the final check and `release_dequeue`.
    match repository
        .github
        .enqueue_detailed(&pull.node_id, head.as_str())
        .await
    {
        // A new queue cycle: what GitHub said when it last dequeued the head no longer applies.
        Ok(_) => {
            if guarded {
                eviction::entered(repository.project, pull.number, &head).await?;
            }
            state::release_dequeue(repository.project, pull.number).await
        }
        Err(failure) if failure.error == Error::GraphQl => {
            // Mergeability can be unknown on the first read or change as the base advances.
            // Use an author-compatible reread so standalone trusted-author PRs reach the permanent
            // refusal hold instead of failing with `outside_author`.
            let current = repository.pull_any(pull.number).await?;
            if current.user.id != pull.user.id || current.user.kind != pull.user.kind {
                return Err(outside_author());
            }
            if current.state == "open"
                && !current.draft
                && !current.merged
                && current.head == pull.head
                && current.mergeable == Some(false)
            {
                return Err(conflicted(pull.number));
            }
            // The base branch's merge queue may have been turned off since the queue read.
            if guarded {
                // Only whether the queue is still there: the refused request already spent what it needed.
                match orbit::main_queue(repository, pull, &head).await {
                    Err(refusal) if reactive::RECORDED.contains(&refusal.code) => {
                        return Err(refusal);
                    }
                    _ => {}
                }
            } else if let Ok(QueueState::Unavailable) = queue_state(repository, pull, &head).await {
                return Err(merge_queue_unavailable());
            }
            if is_permanent_enqueue_refusal(&failure) {
                state::record_dequeue(
                    repository.project,
                    pull.number,
                    &head,
                    Some(state::ENQUEUE_REFUSED),
                )
                .await?;
                let details = mutation_details("enqueue", &failure);
                return Err(state::enqueue_refused(&head, Some(details)));
            }
            Err(mutation_error("enqueue", failure))
        }
        Err(failure) => Err(mutation_error("enqueue", failure)),
    }
}

fn mutation_details(mutation: &str, failure: &QueueError) -> serde_json::Value {
    use serde_json::json;

    let mut details = match failure.error {
        Error::GraphQl => {
            let reason = match mutation {
                "queue_state" => "queue_state_failed",
                "dequeue" => "dequeue_refused",
                _ => "enqueue_refused",
            };
            json!({"reason": reason, "graphql_type": failure.kind, "graphql_message": failure.message})
        }
        Error::Http(status) => {
            let reason = if mutation == "direct_merge" && status == StatusCode::CONFLICT {
                "head_changed"
            } else if status == StatusCode::TOO_MANY_REQUESTS {
                "rate_limited"
            } else if status == StatusCode::REQUEST_TIMEOUT {
                "timeout"
            } else if status.is_server_error() {
                "server_error"
            } else {
                "http_error"
            };
            json!({"reason": reason, "status": status.as_u16()})
        }
        Error::Transport => json!({"reason": "transport"}),
        _ => json!({"reason": "other"}),
    };
    details["mutation"] = mutation.into();
    details
}

fn mutation_error(mutation: &str, failure: impl Into<QueueError>) -> Refusal {
    let failure = failure.into();
    let details = mutation_details(mutation, &failure);
    github_error(failure.error).with_details(details)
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

/// A task enqueue can lose its queue mid-mutation. The next read finds no queue and merges directly, except in Orbit's
/// own repository.
fn merge_queue_unavailable() -> Refusal {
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

fn not_ready() -> Refusal {
    Refusal::conflict(
        "tasks.pr_merge.not_ready",
        "The pull request must be open and ready for review.",
    )
}

fn ci_not_green() -> Refusal {
    Refusal::conflict(
        "tasks.pr_merge.ci_not_green",
        "CI has not passed on the pull request head.",
    )
}

/// Orbit requires the aggregate even before its workflow reports a run. Elsewhere a reported
/// aggregate also needs a trusted success. A commit status carries no App identity.
fn green_ci(scope: CiScope, runs: &[CheckRun], statuses: &[CommitStatus]) -> bool {
    let mut aggregate = false;
    let mut success = false;
    for run in runs {
        if run.status != "completed" || run.failed() {
            return false;
        }
        let passed = run.conclusion.as_deref() == Some("success");
        if run.name == REQUIRED_CHECKS {
            if !passed || run.app.as_ref().map(|app| app.id) != Some(GITHUB_ACTIONS_APP_ID) {
                return false;
            }
            aggregate = true;
        }
        success |= passed;
    }
    let required = scope == CiScope::AllWithAggregate
        || statuses
            .iter()
            .any(|status| status.context == REQUIRED_CHECKS);
    (!required || aggregate)
        && (success || !statuses.is_empty())
        && statuses.iter().all(|status| status.state == "success")
}

/// Refuses unless the Tasks extension is enabled: every reaction needs it, and nothing else.
pub(super) async fn enabled(host: &dyn Host) -> HostResult<()> {
    if !host.extension_enabled(TASKS).await? {
        return Err(disabled(TASKS));
    }
    Ok(())
}

fn disabled(extension: &str) -> Refusal {
    Refusal::conflict(
        "extension.disabled",
        format!("The {extension} extension is disabled."),
    )
}

/// The merge queue policy. Refused as `extension.disabled` while Tasks is disabled.
async fn host_policy(host: &dyn Host) -> HostResult<Arc<dyn TaskMergePolicy>> {
    enabled(host).await?;
    laravel::resolve::<dyn TaskMergePolicy>()
        .await
        .map(Into::into)
        .map_err(service_error)
}

/// Whether Project `project` admits pull requests to the merge queue: never while Tasks is disabled.
pub(super) async fn auto_merge(host: &dyn Host, project: i64) -> HostResult<bool> {
    match host_policy(host).await {
        Ok(policy) => policy.auto_merge(project).await,
        Err(refusal) if refusal.code == "extension.disabled" => Ok(false),
        Err(refusal) => Err(refusal),
    }
}

/// Every Project with `auto_merge` on; none while Tasks is disabled.
pub(super) async fn auto_merge_projects(host: &dyn Host) -> HostResult<Vec<i64>> {
    match host_policy(host).await {
        Ok(policy) => policy.auto_merge_projects().await,
        Err(refusal) if refusal.code == "extension.disabled" => Ok(Vec::new()),
        Err(refusal) => Err(refusal),
    }
}

/// The dependency group `task` belongs to, in merge order; none while Tasks is disabled.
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
    enabled(host).await?;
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
        let pull = |state: &str,
                    draft: bool,
                    merged: bool,
                    merged_at: Option<&str>|
         -> PullRequest {
            serde_json::from_value(serde_json::json!({
                    "number": 7, "node_id": "PR_7",
                    "user": {"id": 18, "login": "orbit-acme[bot]", "type": "Bot"},
                    "head": {"ref": "task", "sha": "0123456789abcdef0123456789abcdef01234567", "repo": null},
                    "base": {"ref": "main", "sha": "0123456789abcdef0123456789abcdef01234568", "repo": null},
                    "state": state, "draft": draft, "merged": merged, "merged_at": merged_at,
                    "merge_commit_sha": "fedcba9876543210fedcba9876543210fedcba98",
                }))
                .unwrap()
        };
        assert_eq!(
            state(&pull("open", false, false, None)).unwrap(),
            PullRequestState::Open
        );
        assert_eq!(
            state(&pull("open", true, false, None)).unwrap(),
            PullRequestState::Draft
        );
        assert_eq!(
            state(&pull("closed", false, false, None)).unwrap(),
            PullRequestState::ClosedUnmerged
        );
        assert_eq!(
            state(&pull("closed", true, false, None)).unwrap(),
            PullRequestState::ClosedUnmerged
        );
        let PullRequestState::Merged(merged) =
            state(&pull("closed", false, true, Some("2026-12-20T10:00:00Z"))).unwrap()
        else {
            panic!("a merged pull request");
        };
        assert_eq!(merged.base_branch, "main");
        assert_eq!(
            merged.merge_commit_sha.as_deref(),
            Some("fedcba9876543210fedcba9876543210fedcba98")
        );
        // A merged answer without its time is no answer: never assumed.
        assert!(state(&pull("closed", false, true, None)).is_err());
    }

    #[test]
    fn green_ci_requires_a_success_and_refuses_failed_or_unfinished_signals() {
        let green_ci = |runs: &[CheckRun], statuses: &[CommitStatus]| {
            super::green_ci(CiScope::All, runs, statuses)
        };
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

    #[tokio::test]
    async fn cached_ci_requires_the_aggregate_on_the_requested_sha_even_on_a_later_page() {
        use axum::{
            Json, Router,
            extract::{Path, Query},
            routing::get,
        };
        use serde_json::json;
        use std::collections::HashMap;

        const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        const MOVED: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let routes = Router::new()
            .route("/repos/hardimpactdev/orbit/rules/branches/main", get(|| async {
                Json(json!([{"type":"merge_queue"}, {"type":"required_status_checks",
                    "parameters":{"required_status_checks":[{"context":REQUIRED_CHECKS,
                        "integration_id":GITHUB_ACTIONS_APP_ID}]}}]))
            }))
            .route("/repos/hardimpactdev/orbit/branches/main", get(|| async {
                Json(json!({"protection":{"required_status_checks":{"contexts":[],"checks":[]}}}))
            }))
            .route("/repos/hardimpactdev/orbit/rules/branches/release", get(|| async { Json(json!([])) }))
            .route("/repos/hardimpactdev/orbit/branches/release", get(|| async {
                Json(json!({"protection":{"required_status_checks":{
                    "contexts":["proofs-spike"],"checks":[{"context":"proofs-spike","app_id":15368}]
                }}}))
            }))
            .route("/repos/hardimpactdev/orbit/commits/{sha}/check-runs", get(
                |Path(sha): Path<String>, Query(query): Query<HashMap<String, usize>>| async move {
                    // The second page always reports the earlier head.
                    let (name, checked) = if query["page"] == 1 {
                        ("proofs-spike", sha.as_str())
                    } else {
                        (REQUIRED_CHECKS, HEAD)
                    };
                    Json(json!({"total_count": 2, "check_runs": [{
                        "name": name, "app": {"id": GITHUB_ACTIONS_APP_ID}, "head_sha": checked,
                        "status": "completed", "conclusion": if name == REQUIRED_CHECKS {"success"} else {"failure"}
                    }]}))
                },
            ))
            .route("/repos/hardimpactdev/orbit/commits/{sha}/status", get(
                |Path(sha): Path<String>| async move {
                    Json(json!({"sha": sha, "total_count": 0, "statuses": []}))
                },
            ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
        let name = "hardimpactdev/orbit";
        let repository = Repository {
            github: RepositoryClient::new(&api, name, "ghs_fixture").unwrap(),
            project: 1,
            name: name.into(),
            app_slug: "orbit".into(),
            bot: Arc::default(),
        };
        let ci = Ci::read(&repository, "main", Commit::parse(HEAD).unwrap())
            .await
            .unwrap();
        assert!(ci.green);
        assert_eq!(ci.runs.len(), 1);
        // Same head, different base. Classic branch protection makes the other job required.
        let release = Ci::read(&repository, "release", ci.head.clone())
            .await
            .unwrap();
        assert!(!release.green && release.settled());
        assert_eq!(release.failure().unwrap().name, "proofs-spike");
        assert!(
            Ci::read(&repository, "main", Commit::parse(MOVED).unwrap())
                .await
                .is_err()
        );
        server.abort();
    }

    /// [`Ci::read`] of one head without the reads it does not need: how GitHub answers each, and what that proves.
    #[tokio::test]
    async fn a_read_proves_the_absence_of_ci_and_asks_for_trees_only_when_nothing_else_decides() {
        use axum::{Json, Router, extract::Path, routing::get};
        use serde_json::{Value, json};
        use std::sync::Mutex;

        const HEAD: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        const GITHUB: &str = "1111111111111111111111111111111111111111";
        const WORKFLOWS: &str = "2222222222222222222222222222222222222222";
        #[derive(Clone)]
        struct Answers {
            rules: (StatusCode, Value),
            protection: Value,
            runs: Value,
            statuses: Value,
            root: (StatusCode, Value),
            files: Value,
        }
        let plan = json!({"message": "Upgrade to GitHub Pro or make this repository public to enable this feature."});
        let bare = Answers {
            rules: (StatusCode::OK, json!([])),
            protection: json!({"required_status_checks": {"contexts": [], "checks": []}}),
            runs: json!([]),
            statuses: json!([]),
            root: (StatusCode::OK, json!({"tree": [], "truncated": false})),
            files: json!([]),
        };
        let with = |change: &dyn Fn(&mut Answers)| {
            let mut answers = bare.clone();
            change(&mut answers);
            answers
        };
        let nested = |files: Value| {
            with(&move |gh| {
                gh.root.1["tree"] = json!([{"path": ".github", "type": "tree", "sha": GITHUB}]);
                gh.files.clone_from(&files);
            })
        };
        let refused = |status, message: &str| {
            let body = json!({"message": message});
            with(&move |gh| gh.rules = (status, body.clone()))
        };
        let run = |status: &str, conclusion: Value| {
            let runs = json!([{"name": "ci", "head_sha": HEAD, "status": status, "conclusion": conclusion}]);
            with(&move |gh| gh.runs.clone_from(&runs))
        };
        let status = |state: &str| {
            let statuses = json!([{"context": "ci", "state": state, "target_url": null}]);
            with(&move |gh| gh.statuses.clone_from(&statuses))
        };
        let (app, orbit) = ("acme/panel", "hardimpactdev/orbit");
        // Each read, whether it proves that the head never gets a check, and how many trees it asked for.
        let cases = [
            ("no rules, no .github", app, bare.clone(), true, 1),
            ("no workflow file", app, nested(json!([])), true, 3),
            (
                "a free plan",
                app,
                with(&|gh| gh.rules = (StatusCode::FORBIDDEN, plan.clone())),
                true,
                1,
            ),
            (
                "a merge queue",
                app,
                with(&|gh| gh.rules.1 = json!([{"type": "merge_queue"}])),
                true,
                1,
            ),
            (
                "a workflow",
                app,
                nested(json!([{"path": "ci.yml", "type": "blob", "sha": GITHUB}])),
                false,
                3,
            ),
            (
                "a truncated tree",
                app,
                with(&|gh| gh.root.1["truncated"] = json!(true)),
                false,
                1,
            ),
            (
                "an unread tree",
                app,
                with(&|gh| gh.root.0 = StatusCode::NOT_FOUND),
                false,
                1,
            ),
            (
                "a failed tree read",
                app,
                with(&|gh| gh.root.0 = StatusCode::BAD_GATEWAY),
                false,
                1,
            ),
            (
                "rules without access",
                app,
                refused(
                    StatusCode::FORBIDDEN,
                    "Resource not accessible by integration",
                ),
                false,
                0,
            ),
            (
                "rules not found",
                app,
                refused(StatusCode::NOT_FOUND, "Not Found"),
                false,
                0,
            ),
            (
                "required workflows",
                app,
                with(&|gh| gh.rules.1 = json!([{"type": "workflows", "parameters": {}}])),
                false,
                0,
            ),
            (
                "a required check",
                app,
                with(&|gh| {
                    gh.rules.1 = json!([{"type": "required_status_checks", "parameters": {
                        "required_status_checks": [{"context": "ci"}]
                    }}]);
                }),
                false,
                0,
            ),
            (
                "classic protection on a free plan",
                app,
                with(&|gh| {
                    gh.rules = (StatusCode::FORBIDDEN, plan.clone());
                    gh.protection["required_status_checks"]["contexts"] = json!(["ci"]);
                }),
                false,
                0,
            ),
            (
                "a pending run",
                app,
                run("in_progress", Value::Null),
                false,
                0,
            ),
            (
                "a failed run",
                app,
                run("completed", json!("failure")),
                false,
                0,
            ),
            ("a pending status", app, status("pending"), false, 0),
            ("a failed status", app, status("failure"), false, 0),
            ("Orbit", orbit, bare.clone(), false, 0),
        ];
        for (case, name, answers, proven, trees) in cases {
            let asked = Arc::new(Mutex::new(Vec::<String>::new()));
            let seen = Arc::clone(&asked);
            let Answers {
                rules,
                protection,
                runs,
                statuses,
                root,
                files,
            } = answers;
            let count = |list: &Value| list.as_array().unwrap().len();
            let runs = json!({"total_count": count(&runs), "check_runs": runs});
            let statuses =
                json!({"sha": HEAD, "total_count": count(&statuses), "statuses": statuses});
            let repo = Router::new()
                .route(
                    "/rules/branches/main",
                    get(move || async move { (rules.0, Json(rules.1)) }),
                )
                .route(
                    "/branches/main",
                    get(move || async move { Json(json!({"protection": protection})) }),
                )
                .route(
                    &format!("/commits/{HEAD}/check-runs"),
                    get(move || async move { Json(runs) }),
                )
                .route(
                    &format!("/commits/{HEAD}/status"),
                    get(move || async move { Json(statuses) }),
                )
                .route(
                    "/git/trees/{sha}",
                    get(move |Path(sha): Path<String>| async move {
                        seen.lock().unwrap().push(sha.clone());
                        match sha.as_str() {
                            HEAD => (root.0, Json(root.1)),
                            GITHUB => (
                                StatusCode::OK,
                                Json(json!({"truncated": false, "tree": [
                                    {"path": "workflows", "type": "tree", "sha": WORKFLOWS}
                                ]})),
                            ),
                            WORKFLOWS => (
                                StatusCode::OK,
                                Json(json!({"truncated": false, "tree": files})),
                            ),
                            _ => panic!("{case}: unexpected tree {sha}"),
                        }
                    }),
                );
            let routes = Router::new().nest(&format!("/repos/{name}"), repo);
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let api = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move { axum::serve(listener, routes).await.unwrap() });
            let repository = Repository {
                github: RepositoryClient::new(&api, name, "ghs_fixture").unwrap(),
                project: 1,
                name: name.into(),
                app_slug: "orbit".into(),
                bot: Arc::default(),
            };
            let ci = Ci::read(&repository, "main", Commit::parse(HEAD).unwrap())
                .await
                .unwrap_or_else(|refusal| panic!("{case}: {}", refusal.code));
            assert_eq!(ci.no_checks(), proven, "{case}");
            assert!(!ci.green, "{case}");
            let asked = asked.lock().unwrap().clone();
            assert_eq!(asked, [HEAD, GITHUB, WORKFLOWS][..trees], "{case}");
            server.abort();
        }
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
        let actions = || required(Some(GITHUB_ACTIONS_APP_ID));
        let auxiliary = || CheckRun {
            name: "lint".into(),
            ..actions()
        };
        let status = |context: &str| CommitStatus {
            context: context.into(),
            state: "success".into(),
            target_url: None,
        };
        let green_ci = |repo: &str, runs: &[CheckRun], statuses: &[CommitStatus]| {
            Ci::from_checks(
                repo,
                "main",
                Commit::parse(&"a".repeat(40)).unwrap(),
                runs.to_vec(),
                statuses.to_vec(),
                &[],
            )
            .green
        };
        let generic = "annotator/design-kit";
        assert!(green_ci(generic, &[auxiliary()], &[]));
        assert!(green_ci(generic, &[], &[status("build")]));
        for repository in ["hardimpactdev/orbit", "HardImpactDev/Orbit", generic] {
            if repository != generic {
                assert!(!green_ci(repository, &[auxiliary()], &[status("build")]));
            }
            let green = |runs: &[CheckRun]| green_ci(repository, runs, &[status("build")]);
            assert!(green(&[actions()]));
            assert!(!green(&[required(Some(42))]));
            assert!(!green(&[required(None)]));
            assert!(!green(&[actions(), required(Some(42))]));
            assert!(!green_ci(
                repository,
                &[auxiliary()],
                &[status(REQUIRED_CHECKS)]
            ));
            for (state, conclusion) in [
                ("in_progress", Some("success")),
                ("queued", None),
                ("completed", Some("skipped")),
                ("completed", Some("neutral")),
                ("completed", Some("failure")),
                ("completed", None),
            ] {
                let run = CheckRun {
                    status: state.into(),
                    conclusion: conclusion.map(str::to_owned),
                    ..actions()
                };
                assert!(
                    !green(&[auxiliary(), run]),
                    "{repository} {state} {conclusion:?}"
                );
            }
            assert!(!green(&[
                actions(),
                CheckRun {
                    conclusion: Some("failure".into()),
                    ..auxiliary()
                }
            ]));
        }
    }

    #[test]
    fn from_checks_preserves_early_failures_while_required_aggregate_is_pending() {
        let head = Commit::parse(&"a".repeat(40)).unwrap();
        let required_gate = [RequiredCheck {
            context: REQUIRED_CHECKS.into(),
            app_id: Some(i64::try_from(GITHUB_ACTIONS_APP_ID).unwrap()),
        }];
        let gh_app = || {
            Some(crate::github::CheckApp {
                id: GITHUB_ACTIONS_APP_ID,
                slug: None,
            })
        };
        let pending_aggregate = CheckRun {
            id: Some(1),
            name: REQUIRED_CHECKS.into(),
            status: "in_progress".into(),
            conclusion: None,
            head_sha: head.as_str().into(),
            details_url: Some("https://github.com/o/r/actions/runs/99/job/1".into()),
            app: gh_app(),
        };
        let failed_sibling = CheckRun {
            id: Some(2),
            name: "CI and monorepo tooling".into(),
            status: "completed".into(),
            conclusion: Some("failure".into()),
            head_sha: head.as_str().into(),
            details_url: Some("https://github.com/o/r/actions/runs/99/job/2".into()),
            app: gh_app(),
        };
        let cancelled_sibling = CheckRun {
            id: Some(3),
            name: "GPUI desktop".into(),
            status: "completed".into(),
            conclusion: Some("cancelled".into()),
            head_sha: head.as_str().into(),
            details_url: Some("https://github.com/o/r/actions/runs/99/job/3".into()),
            app: gh_app(),
        };
        let ci = Ci::from_checks(
            "hardimpactdev/orbit",
            "main",
            head,
            vec![pending_aggregate, failed_sibling, cancelled_sibling],
            vec![],
            &required_gate,
        );
        // Admission semantics remain unchanged while the required aggregate is still pending.
        assert!(!ci.settled());
        assert_eq!(ci.failed_siblings.len(), 0);
        // Early diagnostics still preserve the real failed job and omit cancelled jobs.
        assert_eq!(ci.early_failures.len(), 1);
        assert_eq!(ci.early_failures[0].name, "CI and monorepo tooling");
        // Its workflow is known to feed the required aggregate.
        assert_eq!(ci.required_runs, BTreeSet::from([99]));
    }

    /// The base branch requires only the summary, so nothing but the comparison looks at the failed `lint` behind it. A
    /// rerun keeps the workflow run and gives the job a new ID.
    #[test]
    fn a_job_of_another_workflow_never_stands_in_for_an_evicted_one() {
        const RUN: u64 = 7;
        const OTHER: u64 = 8;
        let group = Commit::parse(&"a".repeat(40)).unwrap();
        let read = |jobs: &[(&str, u64, u64, &str)]| {
            let runs = jobs
                .iter()
                .map(|(name, run, id, conclusion)| CheckRun {
                    id: Some(*id),
                    name: (*name).into(),
                    status: "completed".into(),
                    conclusion: Some((*conclusion).into()),
                    head_sha: group.as_str().into(),
                    details_url: Some(format!(
                        "https://github.com/o/r/actions/runs/{run}/job/{id}"
                    )),
                    app: Some(crate::github::CheckApp {
                        id: GITHUB_ACTIONS_APP_ID,
                        slug: None,
                    }),
                })
                .collect();
            let required = [RequiredCheck {
                context: REQUIRED_CHECKS.into(),
                app_id: Some(i64::try_from(GITHUB_ACTIONS_APP_ID).unwrap()),
            }];
            Ci::from_checks("o/r", "main", group.clone(), runs, vec![], &required)
        };
        let evicted = read(&[
            (REQUIRED_CHECKS, RUN, 1, "failure"),
            ("lint", RUN, 2, "failure"),
            ("lint", OTHER, 3, "success"),
        ])
        .eviction(&group);
        let summary = (REQUIRED_CHECKS, RUN, 11, "success");
        let other = ("lint", OTHER, 13, "success");
        for (case, jobs, repaired) in [
            ("the job is gone", vec![summary, other], false),
            (
                "it is still red",
                vec![summary, ("lint", RUN, 2, "failure"), other],
                false,
            ),
            (
                "its rerun failed",
                vec![summary, ("lint", RUN, 12, "failure"), other],
                false,
            ),
            (
                "its rerun passed",
                vec![summary, ("lint", RUN, 12, "success"), other],
                true,
            ),
            (
                "its rerun passed, the other job did not",
                vec![
                    summary,
                    ("lint", RUN, 12, "success"),
                    ("lint", OTHER, 13, "failure"),
                ],
                true,
            ),
        ] {
            let ci = read(&jobs);
            assert!(ci.green, "{case}");
            assert_eq!(ci.repairs(&evicted.checks), repaired, "{case}");
        }
    }

    #[test]
    fn permanent_enqueue_refusal_distinguishes_policy_and_permission_errors_from_transient_ones() {
        let graphql = |kind: Option<&str>, message: Option<&str>| QueueError {
            error: Error::GraphQl,
            kind: kind.map(str::to_owned),
            message: message.map(str::to_owned),
        };

        // Permanent refusals: missing workflows permission, repository rules, FORBIDDEN.
        for case in [
            graphql(
                Some("UNPROCESSABLE"),
                Some(
                    "Pull request refusing to allow a GitHub App to create or update workflow .github/workflows/ci.yml without workflows permission",
                ),
            ),
            graphql(
                Some("UNPROCESSABLE"),
                Some("Repository rule violations found: Commits must have verified signatures."),
            ),
            graphql(
                Some("FORBIDDEN"),
                Some("Resource not accessible by integration"),
            ),
            graphql(Some("FORBIDDEN"), None),
        ] {
            assert!(
                is_permanent_enqueue_refusal(&case),
                "expected permanent: {case:?}"
            );
        }

        // Transient / retryable errors stay retried via tasks.pr_merge.github.
        for case in [
            graphql(Some("UNPROCESSABLE"), Some("Checks pending. [REDACTED]")),
            graphql(
                Some("UNPROCESSABLE"),
                Some("Required status check \"Required checks\" is expected."),
            ),
            graphql(
                Some("UNPROCESSABLE"),
                Some("Expected head oid does not match current head."),
            ),
            graphql(
                Some("UNPROCESSABLE"),
                Some("Pull request is already in the merge queue."),
            ),
            graphql(
                Some("UNPROCESSABLE"),
                Some("Pull request is not mergeable."),
            ),
            graphql(Some("UNPROCESSABLE"), Some("Checks are pending.")),
            graphql(Some("UNPROCESSABLE"), Some("   ")),
            graphql(Some("UNPROCESSABLE"), None),
            graphql(Some("INTERNAL"), Some("Something went wrong")),
            graphql(Some("RATE_LIMITED"), Some("API rate limit exceeded")),
            graphql(None, Some("Something went wrong")),
            QueueError::from(Error::Transport),
            QueueError::from(Error::Http(StatusCode::BAD_GATEWAY)),
        ] {
            assert!(
                !is_permanent_enqueue_refusal(&case),
                "expected transient: {case:?}"
            );
        }
    }

    #[test]
    fn merge_refusal_attention_message_surfaces_github_reason() {
        let head = Commit::parse(&"a".repeat(40)).unwrap();
        let details = mutation_details(
            "enqueue",
            &QueueError {
                error: Error::GraphQl,
                kind: Some("UNPROCESSABLE".into()),
                message: Some(
                    "Pull request refusing to allow a GitHub App to create or update workflow .github/workflows/ci.yml without workflows permission"
                        .into(),
                ),
            },
        );
        let refusal = state::enqueue_refused(&head, Some(details));
        let msg = merge_refusal_attention_message("hardimpactdev/orbit", 42, &head, &refusal);
        assert!(msg.contains("pull request #42"), "{msg}");
        assert!(msg.contains("without workflows permission"), "{msg}");
        assert!(msg.contains(head.as_str()), "{msg}");

        let direct_details = mutation_details(
            "direct_merge",
            &QueueError::from(Error::Http(StatusCode::METHOD_NOT_ALLOWED)),
        );
        let direct = state::direct_merge_refused(&head, Some(direct_details));
        let direct_msg = merge_refusal_attention_message("hardimpactdev/orbit", 42, &head, &direct);
        assert!(direct_msg.contains("HTTP 405"), "{direct_msg}");
        assert!(direct_msg.contains("pull request #42"), "{direct_msg}");
    }

    #[test]
    fn direct_merge_status_classifies_transient_408_409_429_and_5xx_as_retryable() {
        for permanent in [
            StatusCode::UNAUTHORIZED,
            StatusCode::FORBIDDEN,
            StatusCode::NOT_FOUND,
            StatusCode::METHOD_NOT_ALLOWED,
            StatusCode::UNPROCESSABLE_ENTITY,
        ] {
            assert!(
                is_permanent_direct_merge_status(permanent),
                "expected permanent: {permanent}"
            );
        }
        for transient in [
            StatusCode::REQUEST_TIMEOUT,
            StatusCode::CONFLICT,
            StatusCode::TOO_MANY_REQUESTS,
            StatusCode::INTERNAL_SERVER_ERROR,
            StatusCode::BAD_GATEWAY,
            StatusCode::SERVICE_UNAVAILABLE,
        ] {
            assert!(
                !is_permanent_direct_merge_status(transient),
                "expected transient: {transient}"
            );
        }

        let rate_limited = mutation_details(
            "direct_merge",
            &QueueError::from(Error::Http(StatusCode::TOO_MANY_REQUESTS)),
        );
        assert_eq!(rate_limited["reason"], "rate_limited");
        assert_eq!(rate_limited["status"], 429);

        let timeout = mutation_details(
            "direct_merge",
            &QueueError::from(Error::Http(StatusCode::REQUEST_TIMEOUT)),
        );
        assert_eq!(timeout["reason"], "timeout");
        assert_eq!(timeout["status"], 408);
    }
}
