//! Typed services shared by task review and merge-queue drivers.

use chrono::{DateTime, Utc};
use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use std::sync::Arc;

use orbit_proto::instance_check::Commit;

use crate::{Host, HostResult, OperationFacts, TaskPullRequest};

/// Orbit's own repository. Only the merge queue of its default branch merges it, whatever GitHub or a Project says.
pub const ORBIT_REPOSITORY: &str = "hardimpactdev/orbit";

/// Whether `repository`, in owner/name form, is [`ORBIT_REPOSITORY`]. GitHub ignores the case of both parts.
#[must_use]
pub fn is_orbit(repository: &str) -> bool {
    repository.eq_ignore_ascii_case(ORBIT_REPOSITORY)
}

/// Bump when the Hub can prove updates previously refused. Version 2 omits unchanged patch context.
pub const BASE_UPDATE_PROOF_VERSION: i64 = 2;

/// A pull request head that moved since its approval, for the Hub to prove from Git objects.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaseUpdate {
    /// The base the independent review compared the approved head with. A merge base that differs now proves nothing.
    pub approved_base: Commit,
    /// The head an independent reviewer approved.
    pub approved: Commit,
    /// The base of the published head, which the update must move past: a move back to an older head is no update.
    pub published_base: Commit,
    /// The published head the candidate must build on, for one Orbit pushed: it never rewrites a branch.
    pub onto: Option<Commit>,
    /// The head now on the pull request.
    pub candidate: Commit,
    /// The branch the pull request targets.
    pub target_branch: String,
}

/// How a proven update brought its target in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum BaseUpdateKind {
    /// Clean merges of the target on top of the approved head itself.
    Merge,
    /// The approved commits replayed on the target, with or without clean merges on top.
    Rebase,
}

impl BaseUpdateKind {
    /// The kind as it is recorded.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Merge => "merge",
            Self::Rebase => "rebase",
        }
    }
}

/// What the Hub proved an update from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaseUpdateProof {
    /// How the update brought the target in.
    pub kind: BaseUpdateKind,
    /// The merge base of the approved head and the target.
    pub approved_base: Commit,
    /// The merge base of the new head and the target.
    pub candidate_base: Commit,
    /// The target's tip the proof was made against.
    pub target: Commit,
}

/// Whether a head changed only by a clean update from its target. Only [`Self::Proven`] carries an approval.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum BaseUpdateVerdict {
    /// The head holds the approved patch, integrated without a conflict, and nothing else.
    Proven(BaseUpdateProof),
    /// The update holds or may hold something else, for this fixed reason.
    Unproven(&'static str),
}

/// GitHub's live view of a task pull request, read for a conflict round. The reader has already checked that the pull
/// request is in the Project's repository and that the Orbit GitHub App opened it.
#[derive(Debug, Clone)]
pub struct LivePullRequest {
    /// Number in the Project's repository.
    pub number: u64,
    /// Current head commit.
    pub head: Commit,
    /// Branch the pull request merges from.
    pub head_branch: String,
    /// The base commit GitHub computed mergeability against.
    pub base: Commit,
    /// Branch the pull request targets.
    pub base_branch: String,
    /// The live tip of the target branch, read separately from the pull request.
    pub base_tip: Commit,
    /// Open and not merged.
    pub open: bool,
    /// A draft pull request.
    pub draft: bool,
    /// GitHub's answer: `None` while it still computes mergeability.
    pub mergeable: Option<bool>,
    /// Whether the head is in GitHub's merge queue.
    pub queued: bool,
}

/// GitHub's live answer to whether a task pull request is open, draft, closed unmerged or merged. A closed pull request
/// is never taken for a merged one: only GitHub's own `merged` answer is.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum PullRequestState {
    /// Open, ready for review (not draft), and not merged.
    Open,
    /// Open as a draft pull request, and not merged.
    Draft,
    /// Closed without a merge.
    ClosedUnmerged,
    /// Merged.
    Merged(MergedPullRequest),
}

/// The facts of a merged pull request that GitHub reports.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MergedPullRequest {
    /// The branch it merged into.
    pub base_branch: String,
    /// Its head when it merged, when GitHub names a full commit.
    pub head: Option<Commit>,
    /// When GitHub merged it.
    pub merged_at: DateTime<Utc>,
    /// The commit GitHub's merge created on the base branch, when it reports one.
    pub merge_commit_sha: Option<String>,
}

/// What a signed GitHub event did to a task's conflict round.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ConflictCheck {
    /// Nothing: no confirmed conflict, or the task is not eligible. Queue admission may go on.
    None,
    /// A conflict round started for this event.
    Started,
    /// A round already runs or waits for recovery: the pull request is not admitted to the queue.
    Repairing,
}

/// Hub environment variable for the repository-scoped GitHub account allowlist.
pub const TRUSTED_REVIEWERS_ENV: &str = "ORBIT_TASKS_GITHUB_REVIEWERS";

/// The Project and source branch reserved for a provisioned task.
#[derive(Debug, PartialEq, Eq)]
pub struct TaskBranch {
    /// The Project that owns the task.
    pub project: i64,
    /// The branch provisioned for the task.
    pub name: String,
}

/// A task's Project and its publication, if the task has reached GitHub.
#[derive(Debug)]
pub struct TaskMergeTarget {
    /// The Project that owns the task.
    pub project: i64,
    /// The pull request the Tasks extension published, retained after its Instance is removed.
    pub pull_request: Option<TaskPullRequest>,
}

/// Selects task publications associated with a GitHub delivery.
#[derive(Debug)]
#[non_exhaustive]
pub enum TaskPublicationMatch {
    /// A pull request in the Project's repository.
    Number(u64),
    /// The commit recorded when Tasks published the pull request.
    Commit(Commit),
    /// Every task publication in the Project, as a push to its default branch concerns.
    Any,
}

/// A GitHub record that can request a fix-up on an Orbit task pull request.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum FeedbackSource {
    /// A submitted pull request review.
    Review(u64),
    /// A comment on a pull request diff.
    ReviewComment(u64),
    /// A comment in the pull request conversation.
    ConversationComment(u64),
    /// Red CI on a published head: at most one round per head.
    Checks(Commit),
}

impl FeedbackSource {
    /// The key prefix of [`Self::Checks`].
    pub const CHECKS: &'static str = "checks:";

    /// A stable identity with distinct namespaces for GitHub's record types.
    pub fn key(&self) -> String {
        match self {
            Self::Review(id) => format!("review:{id}"),
            Self::ReviewComment(id) => format!("review_comment:{id}"),
            Self::ConversationComment(id) => format!("issue_comment:{id}"),
            Self::Checks(head) => format!("{}{}", Self::CHECKS, head.as_str()),
        }
    }
}

/// The actionable content and provenance of a signed GitHub delivery.
#[derive(Debug, Clone)]
pub struct GitHubFeedback {
    /// GitHub repository in owner/name form.
    pub repository: String,
    /// Source record used to deduplicate deliveries.
    pub source: FeedbackSource,
    /// GitHub account ID of the author.
    pub reviewer: u64,
    /// Link to the source review or comment.
    pub url: String,
    /// Requested change.
    pub body: String,
    /// File and line when the feedback was left on a diff.
    pub location: Option<(String, Option<u64>)>,
    /// Commit the review or diff comment targets, when GitHub supplies one.
    pub commit: Option<Commit>,
    /// Set when GitHub evicted the green head from its merge queue for red CI.
    pub eviction: Option<Eviction>,
}

/// GitHub's eviction of a green head for red CI. Only a newer green attempt of each red check on the merge group proves the
/// failure over. The head was green all along, so its own checks prove nothing.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Eviction {
    /// The head of the merge group that shows the red checks. `None` when none can be told apart from a newer attempt, so
    /// nothing proves the failure over.
    pub group: Option<Commit>,
    /// The red checks. Empty without a `group`.
    pub checks: Vec<EvictedCheck>,
}

/// One attempt of a red check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvictedCheck {
    /// The check run's name, or the commit status context.
    pub name: String,
    /// The App that reported the check run.
    pub app: Option<u64>,
    /// The GitHub Actions workflow run of the job. A rerun keeps it, and another workflow with a job of the same name has
    /// its own.
    pub run: Option<u64>,
    /// The check run ID, which a newer attempt exceeds. `None` for a commit status, which keeps only its last result.
    pub id: Option<u64>,
}

/// Result of admitting one feedback source on a task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum FeedbackAdmission {
    /// The task recorded a repair request.
    Recorded,
    /// This source already has a fix-up that is still in progress.
    Pending,
    /// The task is unavailable or the source already has a completed fix-up.
    Ignored,
}

/// A GitHub delivery that may change merge eligibility.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum MergeEvent {
    /// CI finished on a commit, with PR numbers when GitHub supplies them.
    Checks {
        /// Commit GitHub checked.
        head: Commit,
        /// Associated pull requests, if GitHub identified any.
        pulls: Vec<u64>,
        /// Branches GitHub associated with the check, if supplied.
        branches: Vec<String>,
        /// Whether the check passed. A red check only makes the Hub read the pull request for a conflict.
        green: bool,
        /// The check that concluded red, when the delivery names one. It is recorded at once as the head's first
        /// failure, so a rerun that turns it green before the next read cannot hide it.
        failed: Option<FailedCheck>,
    },
    /// CI started or was re-requested on a commit, with PR numbers when GitHub supplies them.
    /// Used only to refresh tasks that already hold hosted-CI `check_failed` attention or an
    /// unconfirmed `claimed` retry, without reading GitHub for unaffected tasks.
    ChecksRunning {
        /// Commit GitHub is checking.
        head: Commit,
        /// Associated pull requests, if GitHub identified any.
        pulls: Vec<u64>,
    },
    /// A branch moved. A push to a Project's default branch makes its task pull requests worth reading for a conflict.
    Push {
        /// The branch that moved.
        branch: String,
        /// The default branch of the repository, if supplied by the delivery.
        default_branch: Option<String>,
        /// Its tip until then, if supplied by the delivery.
        before: Option<Commit>,
        /// Its new tip.
        head: Commit,
        /// GitHub's time of the last push to the repository, in seconds, if supplied by the delivery.
        pushed_at: Option<i64>,
    },
    /// A pull request became ready or changed its head.
    PullRequest {
        /// Number in the Project's repository.
        number: u64,
        /// Head at delivery time.
        head: Commit,
        /// The pull request was reopened: a fresh request to queue it, which ends a manual dequeue's hold.
        reopened: bool,
    },
    /// GitHub added a pull request to its merge queue. Refreshes live queue membership for held
    /// pull requests without triggering admission.
    Enqueued {
        /// Number in the Project's repository.
        number: u64,
    },
    /// A pull request closed as merged and may unblock its dependency group.
    Merged {
        /// Number in the Project's repository.
        number: u64,
        /// The merged pull request's head.
        head: Commit,
        /// When GitHub recorded the merge, if supplied by the delivery.
        merged_at: Option<DateTime<Utc>>,
        /// The commit the merge created on the base branch, if supplied by the delivery.
        merge_commit_sha: Option<String>,
    },
    /// GitHub requested checks for a synthetic merge group that includes this pull request.
    MergeGroup {
        /// The pull request identified in the merge queue ref.
        number: u64,
        /// The synthetic merge group commit, when GitHub supplies it.
        group: Option<Commit>,
        /// GitHub's commit timestamp for the synthetic merge group, when supplied.
        group_at: Option<DateTime<Utc>>,
    },
    /// GitHub took a pull request out of its merge queue.
    Dequeued {
        /// Number in the Project's repository.
        number: u64,
        /// The pull request head at delivery time.
        head: Commit,
        /// GitHub's reason, such as `MERGE_CONFLICT`, `CI_FAILURE`, `CI_TIMEOUT` or `MANUAL`.
        reason: Option<String>,
    },
    /// GitHub destroyed a merge group that included this pull request.
    MergeGroupDestroyed {
        /// The pull request identified in the merge queue ref.
        number: u64,
        /// The synthetic merge group commit.
        group: Option<Commit>,
        /// GitHub's commit timestamp for the synthetic merge group, when supplied.
        group_at: Option<DateTime<Utc>>,
        /// GitHub's reason, such as `merged`, `invalidated` or `dequeued`.
        reason: Option<String>,
    },
    /// Actionable feedback on a pull request.
    Feedback {
        /// Number in the Project's repository.
        number: u64,
        /// The request and its GitHub provenance.
        feedback: GitHubFeedback,
    },
}

/// A check that concluded red on a commit, as a webhook names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailedCheck {
    /// The check run's name, or the commit status context.
    pub name: String,
    /// The check run ID, when GitHub supplies one.
    pub id: Option<u64>,
    /// The GitHub Actions workflow run ID, read from the check run's details URL.
    pub run: Option<u64>,
}

/// Facts owned by the Tasks extension.
pub trait TaskReviews: Send + Sync + 'static {
    /// Finds the provisioned branch for a top-level task.
    fn branch<'a>(
        &'a self,
        host: &'a dyn Host,
        task: i64,
    ) -> BoxFuture<'a, HostResult<Option<TaskBranch>>>;

    /// Checks the task's latest review receipt on this exact commit.
    fn approved<'a>(&'a self, task: i64, commit: &'a Commit) -> BoxFuture<'a, HostResult<bool>>;

    /// Finds a top-level task and its Hub-recorded pull request, if any.
    fn merge_target(&self, task: i64) -> BoxFuture<'_, HostResult<Option<TaskMergeTarget>>>;

    /// Finds top-level tasks with a publication matching this delivery in the Project.
    fn published_tasks(
        &self,
        project: i64,
        matching: TaskPublicationMatch,
    ) -> BoxFuture<'_, HostResult<Vec<(i64, u64)>>>;

    /// The Projects with an open top-level task that published a pull request.
    fn published_projects(&self) -> BoxFuture<'_, HostResult<Vec<i64>>>;

    /// Records why the task's pull request is not in the merge queue, or clears it with `None`. `task:show` shows it as
    /// `last_admission_refusal`. Changes nothing when the stored reason is the same.
    fn set_admission_refusal(
        &self,
        task: i64,
        reason: Option<String>,
    ) -> BoxFuture<'_, HostResult<()>>;

    /// The refusal [`TaskReviews::set_admission_refusal`] last recorded on the task, if any.
    fn admission_refusal(&self, task: i64) -> BoxFuture<'_, HostResult<Option<String>>>;

    /// Considers a signed GitHub event that may show a conflict on the task's published pull request. Takes the task
    /// lock itself, so call it without holding it. Every refusal is silent: the task stays as it is. `mergeable` is
    /// GitHub's mergeability the caller just read: unless it is `Some(false)` no round can start, so only a running
    /// round is reported and GitHub is not read again.
    fn conflict_event(
        &self,
        host: Arc<dyn Host>,
        task: i64,
        number: u64,
        mergeable: Option<bool>,
    ) -> BoxFuture<'_, HostResult<ConflictCheck>>;

    /// Whether [`TaskReviews::record_feedback`] would act on this feedback: record a fix-up, or flag the task at its
    /// red CI limit. Changes nothing, so feedback the task ignores leaves the merge queue alone. The caller owns the
    /// task lock.
    fn admits_feedback<'a>(
        &'a self,
        task: i64,
        feedback: &'a GitHubFeedback,
    ) -> BoxFuture<'a, HostResult<bool>>;

    /// Appends a fix-up and holds merge eligibility. The caller owns the task lock.
    fn record_feedback(
        &self,
        task: i64,
        feedback: GitHubFeedback,
    ) -> BoxFuture<'_, HostResult<FeedbackAdmission>>;

    /// Dispatches a pending fix-up after confirming the PR is out of the merge queue.
    fn dispatch_feedback<'a>(
        &'a self,
        host: &'a dyn Host,
        task: i64,
    ) -> BoxFuture<'a, HostResult<()>>;
}

/// The Hub-internal entry point for requesting a task PR's queue admission.
pub trait TaskMergeQueue: Send + Sync + 'static {
    /// Verify the existing task PR and return it to draft before revising it.
    fn restore_draft(
        &self,
        task: i64,
        previous: TaskPullRequest,
        next: Commit,
    ) -> BoxFuture<'_, HostResult<()>>;
    /// Processes a verified GitHub delivery and returns the number of tasks acted on.
    fn github_event(&self, project: i64, event: MergeEvent) -> BoxFuture<'_, HostResult<usize>>;

    /// Considers a newly published task PR, whose CI may have finished before publication was recorded.
    fn task_published(&self, task: i64) -> BoxFuture<'_, HostResult<()>>;

    /// Reads a task pull request for a conflict round, with or without `auto_merge`. Refuses a pull request outside the
    /// Project's repository or not opened by the Orbit GitHub App.
    fn conflict_pull(
        &self,
        project: i64,
        number: u64,
    ) -> BoxFuture<'_, HostResult<LivePullRequest>>;

    /// Reads whether a task pull request is open, closed unmerged or merged, with or without `auto_merge`. Refuses a
    /// pull request outside the Project's repository or not opened by the Orbit GitHub App. A reader that cannot ask
    /// GitHub refuses with `503`, so a caller that needs a confirmed merge fails closed.
    fn pull_state(
        &self,
        _project: i64,
        _number: u64,
    ) -> BoxFuture<'_, HostResult<PullRequestState>> {
        Box::pin(async {
            Err(crate::Refusal::new(
                503,
                "github.unavailable",
                "GitHub could not be read. Nothing changed.",
            ))
        })
    }

    /// Reads a task pull request for `task:cancel` and changes nothing: open, merged, or closed. A pull request Orbit can
    /// never close answers [`PullRequestState::ClosedUnmerged`], as [`Self::close_pull_request`] does. GitHub that cannot
    /// be reached refuses with `503 github.unavailable`.
    fn cancellable_pull_request(
        &self,
        project: i64,
        number: u64,
    ) -> BoxFuture<'_, HostResult<PullRequestState>>;

    /// Closes a task pull request for `task:cancel`, after taking it out of GitHub's merge queue when it is queued. A
    /// merged pull request is never closed: the answer is its merge, which wins over the cancel. A pull request already
    /// closed, or one Orbit can never close (no GitHub connection, gone, outside the Project's repository or not opened by
    /// the Orbit GitHub App), answers [`PullRequestState::ClosedUnmerged`] so the task can still be cancelled. GitHub
    /// that cannot be reached refuses with `503 github.unavailable`, and nothing changed.
    fn close_pull_request(
        &self,
        project: i64,
        number: u64,
    ) -> BoxFuture<'_, HostResult<PullRequestState>>;

    /// Takes a pull request out of GitHub's merge queue, if it is queued.
    fn withdraw(&self, project: i64, number: u64) -> BoxFuture<'_, HostResult<()>>;

    /// Starts a `tasks.pr_merge` Operation. Its success means GitHub accepted the enqueue.
    fn start(&self, task: i64, pull_request: u64) -> BoxFuture<'_, HostResult<OperationFacts>>;
}

/// The Tasks extension's merge queue policy: whether a Project admits pull requests to GitHub's merge queue
/// (`auto_merge`) and the declared order of task dependency groups. While Tasks is disabled, no Project admits one.
pub trait TaskMergePolicy: Send + Sync + 'static {
    /// Whether Project `project` has `auto_merge` on.
    fn auto_merge(&self, project: i64) -> BoxFuture<'_, HostResult<bool>>;

    /// Every Project with `auto_merge` on, in ID order.
    fn auto_merge_projects(&self) -> BoxFuture<'_, HostResult<Vec<i64>>>;

    /// The dependency group `task` belongs to in Project `project`, in merge order; empty when it belongs to none.
    fn dependency_group(&self, project: i64, task: i64) -> BoxFuture<'_, HostResult<Vec<i64>>>;

    /// Records `tasks` as one dependency group in merge order. Recording the same group again changes nothing; a group
    /// that overlaps another is refused with `tasks.dependency_merge.invalid_group`.
    fn register_dependency_group(
        &self,
        project: i64,
        tasks: Vec<i64>,
    ) -> BoxFuture<'_, HostResult<()>>;
}
