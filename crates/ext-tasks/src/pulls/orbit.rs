//! The one admission guard for Orbit's own repository (`task/publish-and-merge`): its pull requests only ever enter the
//! merge queue of its `main`. Manual, automatic, dependency group and standalone admission all queue through
//! [`super::enqueue`], which asks [`confirm`] right before it writes, however long the admission waited.
//!
//! The pin is the repository's name, never something discovered: a missing queue, unreadable rules or a Project that
//! says otherwise refuse, and nothing falls back to a direct merge. GitHub pins only the head in the queue request, so a
//! retarget after the last read is not excluded.

use orbit_extension::{
    HostLock,
    task_merge::{ORBIT_REPOSITORY, is_orbit},
};
use serde_json::json;

use super::{
    Author, Ci, Commit, Error, GITHUB_ACTIONS_APP_ID, Host, HostResult, PullRequest, QueueState,
    REQUIRED_CHECKS, Refusal, Repository, TASKS, TaskReviews, admissible, auto_merge_enabled,
    dependency_group,
    eviction::{self, Entry},
    github_error, mutation_error, not_ready, outside_author, outside_task, reactive,
    same_repository,
};
use crate::{
    github::QueueTarget,
    model::HoldReason,
    problem::{self, Decision},
};

/// The default branch whose merge queue is the only way in.
const BRANCH: &str = "main";

/// The Project does not name Orbit's repository and default branch.
pub(super) const PROJECT: &str = "tasks.pr_merge.orbit_project";
/// The pull request does not merge into `main` of Orbit's repository.
pub(super) const BASE: &str = "tasks.pr_merge.orbit_base";
/// GitHub does not show `main` as the default branch of Orbit's repository.
pub(super) const DEFAULT: &str = "tasks.pr_merge.orbit_default";
/// `main` has no merge queue, or the pull request belongs to another one.
pub(super) const QUEUE: &str = "tasks.pr_merge.orbit_queue";
/// The rules of `main` are unreadable or do not require what admission relies on.
pub(super) const POLICY: &str = "tasks.pr_merge.orbit_policy";
/// GitHub failed to answer the rules or the protection of `main`. A failed read like any other, so callers return it
/// and the next delivery, event or tick reads again. Its own code only says what could not be read, and who helps.
pub(super) const UNREAD: &str = "tasks.pr_merge.orbit_policy_unread";

/// Whose admission the guard decides again right before the write.
#[derive(Clone, Copy)]
pub(super) enum Gate<'a> {
    /// A task's pull request, admitted as part of the dependency group `group`, or alone when that is empty.
    Task {
        reviews: &'a dyn TaskReviews,
        task: i64,
        group: &'a [i64],
    },
    /// A pull request no task published.
    Standalone { reviews: &'a dyn TaskReviews },
}

/// Whether this admission is Orbit's: the connection or the Project as it is now names its repository. One of them is
/// enough, so a Project that changed in between is refused by [`target`] instead of passing as another repository.
pub(super) async fn protects(host: &dyn Host, repository: &Repository) -> HostResult<bool> {
    if is_orbit(&repository.name) {
        return Ok(true);
    }
    names(host, repository.project).await
}

/// Whether Project `project` names Orbit's repository.
pub(super) async fn names(host: &dyn Host, project: i64) -> HostResult<bool> {
    Ok(host
        .project_by_id(project)
        .await?
        .and_then(|project| project.github_repository)
        .is_some_and(|name| is_orbit(&name)))
}

/// Refuses unless the connection, the Project and the pull request all name Orbit's repository and `main`.
pub(super) async fn target(
    host: &dyn Host,
    repository: &Repository,
    pull: &PullRequest,
) -> HostResult<()> {
    let project = host.project_by_id(repository.project).await?;
    let pinned = is_orbit(&repository.name)
        && project.is_some_and(|project| {
            project.github_repository.as_deref().is_some_and(is_orbit)
                && project.default_branch.as_deref() == Some(BRANCH)
        });
    if !pinned {
        return Err(Refusal::conflict(
            PROJECT,
            format!(
                "The Project does not use {ORBIT_REPOSITORY} with the default branch {BRANCH}. Whoever manages the Hub must correct the Project."
            ),
        ));
    }
    if !same_repository(pull, ORBIT_REPOSITORY) || pull.base.name != BRANCH {
        return Err(wrong_base());
    }
    Ok(())
}

/// Refuses unless `ci` was read with rules of `main` that GitHub showed, and that require its merge queue and the
/// aggregate of GitHub Actions. Whether the checks passed is [`Ci::green`]'s answer.
pub(super) fn policy(ci: &Ci) -> HostResult<()> {
    let gap = match &ci.ruleset {
        _ if ci.base != BRANCH => return Err(wrong_base()),
        None => "GitHub does not show the rules of",
        Some(rules) if !rules.merge_queue => "No rule requires the merge queue on",
        Some(_)
            if !ci.required.iter().any(|check| {
                check.context == REQUIRED_CHECKS
                    && check.app_id.and_then(|id| u64::try_from(id).ok())
                        == Some(GITHUB_ACTIONS_APP_ID)
            }) =>
        {
            "No rule requires `Required checks` from GitHub Actions on"
        }
        Some(_) => return Ok(()),
    };
    Err(Refusal::conflict(
        POLICY,
        format!(
            "{gap} {BRANCH}. A repository administrator of {ORBIT_REPOSITORY} must repair its rules or the Orbit GitHub App's access to them."
        ),
    ))
}

/// The failure `error` of reading what branch `base` requires: [`UNREAD`] for Orbit's `main`, and any other failed read
/// elsewhere. `error` carries no words of GitHub.
pub(super) fn unread(repository: &Repository, base: &str, error: Error) -> Refusal {
    if !is_orbit(&repository.name) || base != BRANCH {
        return github_error(error);
    }
    Refusal::new(
        502,
        UNREAD,
        format!(
            "Orbit could not read what {BRANCH} requires: {error}. It reads that again by itself. If this stays, a repository administrator of {ORBIT_REPOSITORY} must check the rules of {BRANCH} and GitHub's status."
        ),
    )
}

/// Shows on `task` that `unread` keeps its otherwise eligible `pull` waiting. A refusal the task waits with is read back by
/// the repairs, reruns and outages it names, so it stays and the hold beside it says this. A queued pull request waits for
/// nothing: GitHub says whether it is, and only without that answer the recorded admission does.
pub(super) async fn show_unread(
    reviews: &dyn TaskReviews,
    repository: &Repository,
    task: i64,
    pull: &PullRequest,
) -> HostResult<()> {
    let head = Commit::parse(&pull.head.sha).ok_or_else(|| github_error(Error::Response))?;
    let queued = match queue(repository, pull, &head).await {
        Ok(state) => state == QueueState::Queued,
        Err(refusal) if reactive::RECORDED.contains(&refusal.code) => false,
        Err(_) => crate::publish::admitted(task).await?.is_some(),
    };
    if queued {
        return hide_unread(reviews, task).await;
    }
    problem::settle(task, Decision::Policy, Some(HoldReason::PolicyUnread)).await?;
    if !waits(reviews, task).await? {
        reviews
            .set_admission_refusal(task, Some(UNREAD.to_owned()))
            .await?;
    }
    Ok(())
}

/// Ends what [`show_unread`] showed: its hold and its own refusal, never another one.
pub(super) async fn hide_unread(reviews: &dyn TaskReviews, task: i64) -> HostResult<()> {
    problem::settle(task, Decision::Policy, None).await?;
    if reviews.admission_refusal(task).await?.as_deref() == Some(UNREAD) {
        reviews.set_admission_refusal(task, None).await?;
    }
    Ok(())
}

/// The policy was read completely for the pull request of `task`, whatever admission decides next.
pub(super) async fn policy_read(
    reviews: &dyn TaskReviews,
    repository: &Repository,
    task: i64,
) -> HostResult<()> {
    if is_orbit(&repository.name) {
        hide_unread(reviews, task).await?;
    }
    Ok(())
}

/// Whether the task waits with a refusal that later passes read back.
pub(super) async fn waits(reviews: &dyn TaskReviews, task: i64) -> HostResult<bool> {
    Ok(matches!(
        reviews.admission_refusal(task).await?.as_deref(),
        Some(
            super::repairs::MAIN_RED
                | super::red_ci::CI_INFRA_FAILURE
                | super::retry::CI_RETRY
                | super::retry::CI_REPEATED
        )
    ))
}

/// Whether `pull` is in the merge queue of `main` at `head` or may enter it, also after GitHub removed it
/// ([`eviction::read`]). Never [`QueueState::Unavailable`]: without that queue it refuses.
pub(super) async fn queue(
    repository: &Repository,
    pull: &PullRequest,
    head: &Commit,
) -> HostResult<QueueState> {
    Ok(match entry(repository, pull, head).await? {
        Entry::Queued => QueueState::Queued,
        Entry::Open(_) => QueueState::Available,
    })
}

async fn entry(repository: &Repository, pull: &PullRequest, head: &Commit) -> HostResult<Entry> {
    let live = main_queue(repository, pull, head).await?;
    eviction::read(repository.project, pull.number, head, &live).await
}

/// The merge queue of `main` with `pull` at `head`, refused unless the pull request would enter that queue. Its head, base,
/// queue and queue events, the queue of `main` and its tip come from one read.
pub(super) async fn main_queue(
    repository: &Repository,
    pull: &PullRequest,
    head: &Commit,
) -> HostResult<QueueTarget> {
    let live = repository
        .github
        .queue_target(&pull.node_id, BRANCH)
        .await
        .map_err(|failure| mutation_error("queue_state", failure))?;
    if live.head != head.as_str() {
        return Err(head_changed());
    }
    if !live.open || live.draft {
        return Err(not_ready());
    }
    if !live.base_repository.as_deref().is_some_and(is_orbit) || live.base_branch != BRANCH {
        return Err(wrong_base());
    }
    if !is_orbit(&live.repository) || live.default_branch.as_deref() != Some(BRANCH) {
        return Err(Refusal::conflict(
            DEFAULT,
            format!(
                "GitHub does not show {BRANCH} as the default branch of {ORBIT_REPOSITORY}. A repository administrator must make it the default branch again."
            ),
        ));
    }
    if live.branch_queue.is_none() {
        return Err(wrong_queue("has no merge queue"));
    }
    if live.pull_queue != live.branch_queue {
        return Err(wrong_queue(
            "has another merge queue than the pull request would enter",
        ));
    }
    Ok(live)
}

/// Everything admission rests on, read again right before the queue request. Nothing `pull` or an earlier read showed
/// counts, apart from the identity and `head` it must still have. Returns the held PR-state leaf lock so the caller
/// serializes its claim, mutation and post-mutation state updates against concurrent dequeue webhooks.
pub(super) async fn confirm(
    host: &dyn Host,
    repository: &Repository,
    pull: &PullRequest,
    head: &Commit,
    gate: Gate<'_>,
) -> HostResult<(Entry, HostLock)> {
    let live = repository.pull_any(pull.number).await?;
    if live.node_id != pull.node_id || live.user != pull.user {
        return Err(outside_author());
    }
    if live.state != "open" || live.draft || live.merged {
        return Err(not_ready());
    }
    target(host, repository, &live).await?;
    let now = Commit::parse(&live.head.sha).ok_or_else(|| github_error(Error::Response))?;
    let ci = Ci::read(repository, BRANCH, now.clone()).await?;
    gate.admits(host, repository, &live, &ci).await?;
    if now != *head {
        return Err(head_changed());
    }
    let state_lock = host
        .lock(
            TASKS,
            &reactive::state_lock(repository.project, pull.number),
        )
        .await?;
    let entry = entry(repository, &live, head).await?;
    // GitHub was read for the last time. What the Hub itself records can have changed meanwhile.
    auto_merge_enabled(host, repository.project).await?;
    target(host, repository, &live).await?;
    gate.still_admits(host, repository, &live, &ci).await?;
    Ok((entry, state_lock))
}

impl Gate<'_> {
    async fn admits(
        self,
        host: &dyn Host,
        repository: &Repository,
        pull: &PullRequest,
        ci: &Ci,
    ) -> HostResult<()> {
        let author = repository.author(pull).await?;
        match self {
            Self::Task {
                reviews,
                task,
                group,
            } => {
                if author != Author::App {
                    return Err(outside_author());
                }
                if !reviews.branch(host, task).await?.is_some_and(|branch| {
                    branch.project == repository.project && branch.name == pull.head.name
                }) {
                    return Err(outside_task());
                }
                if dependency_group(host, repository.project, task).await? != group {
                    return Err(Refusal::conflict(
                        "tasks.pr_merge.dependency_waiting",
                        "The task's dependency group changed during its admission.",
                    ));
                }
                admissible(host, reviews, task, repository, pull, Ok(Some(ci)))
                    .await
                    .map(drop)
            }
            Self::Standalone { reviews } => {
                reactive::unclaimed(reviews, repository.project, pull.number).await?;
                reactive::standalone_admissible(host, repository, pull, author, ci).await
            }
        }
    }

    /// [`Self::admits`] from the Hub's records alone. A task's gate asks GitHub nothing twice: the App bot's account is
    /// known, `ci` is given and verified hosted CI is recorded.
    async fn still_admits(
        self,
        host: &dyn Host,
        repository: &Repository,
        pull: &PullRequest,
        ci: &Ci,
    ) -> HostResult<()> {
        match self {
            Self::Task { .. } => self.admits(host, repository, pull, ci).await,
            Self::Standalone { reviews } => {
                reactive::unclaimed(reviews, repository.project, pull.number).await?;
                reactive::unheld(repository, pull.number, &ci.head).await
            }
        }
    }
}

/// Orbit's repository reached the direct merge, which it must never do.
pub(super) fn never_direct() -> Refusal {
    wrong_queue("only takes pull requests through its merge queue")
}

fn wrong_base() -> Refusal {
    Refusal::conflict(
        BASE,
        format!(
            "The pull request does not merge into {BRANCH} of {ORBIT_REPOSITORY}. Its author must retarget it."
        ),
    )
}

fn wrong_queue(what: &str) -> Refusal {
    Refusal::conflict(
        QUEUE,
        format!(
            "{BRANCH} {what}. A repository administrator of {ORBIT_REPOSITORY} must restore the merge queue of {BRANCH}."
        ),
    )
}

/// The head moved during admission. The next event or tick reads the new one.
fn head_changed() -> Refusal {
    github_error(Error::Response)
        .with_details(json!({"mutation": "enqueue", "reason": "head_changed"}))
}
