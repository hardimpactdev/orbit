//! The Tasks extension's side of its pull requests: its reaction to every verified GitHub delivery
//! (`task/publish-and-merge`), and which task published a pull request (`pull-request/list`).

use chrono::{DateTime, Utc};
use futures::future::BoxFuture;
use orbit_proto::instance_check::Commit;

use crate::HostResult;

/// A pull request to find the publishing task of.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct PullRequestRef {
    /// The Project it is listed under.
    pub project: i64,
    /// Its GitHub link, which names the repository and the number.
    pub url: String,
}

/// The task that published a pull request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublishingTask {
    /// Task ID.
    pub id: i64,
    /// The task's permanent number within its Project.
    pub number: i64,
    /// The Project's current short code.
    pub project_code: String,
    /// The tokens its card shows; `None` when nothing was recorded.
    pub tokens: Option<u64>,
}

/// What the Tasks extension knows and does about pull requests.
pub trait TaskPullRequests: Send + Sync + 'static {
    /// Pull request `number` in Project `project`'s repository closed as merged into `base` (the delivery's base
    /// branch, when it names one) at `merged_at`, with `head` as its merged head when known. The open task that
    /// published it records the merge and ends, whoever merged it and whatever its merged head, when `base` is the
    /// Project's default branch. A task still at work ends too when `head` is its recorded publication; otherwise its
    /// merge is held. Answers how many tasks it matched; a delivery repeated after the end matches none.
    ///
    /// `merge_commit_sha` is the commit GitHub's merge created on `base`, when the delivery names it. The task records
    /// it with the merge so a later live release containing it can verify the task deployed; a task merged without it
    /// is never verified. Without `merged_at`, which a delivery can leave out, the task records the merge as of now, and
    /// how long the merge takes to production stays unknown.
    fn merged(
        &self,
        project: i64,
        number: u64,
        base: Option<String>,
        head: Option<Commit>,
        merge_commit_sha: Option<String>,
        merged_at: Option<DateTime<Utc>>,
    ) -> BoxFuture<'_, HostResult<usize>>;

    /// A person, not a bot, changed open pull request `number` in Project `project`'s repository on GitHub: converted
    /// it to a draft, marked it ready for review, added it to the merge queue, reopened it, or removed it from the
    /// queue. The open task that published it records the touch, so it is not touchless. Answers how many tasks
    /// recorded it; a task touched before records nothing again.
    fn touched(&self, project: i64, number: u64) -> BoxFuture<'_, HostResult<usize>>;

    /// Pull request `number` in Project `project`'s repository closed without merging. The open task that published it,
    /// with no recorded merge, is cancelled in the background as `tasks.cancel` once its task lock is free, unless GitHub
    /// then shows the pull request reopened (nothing changes) or merged (the merge is recorded instead), or an end already
    /// waits for its safety wake. Answers how many tasks it matched; a standalone pull request matches none.
    fn closed_unmerged(&self, project: i64, number: u64) -> BoxFuture<'_, HostResult<usize>>;

    /// The task that published each of `pulls`, in their order, in one query for all of them. An ended or archived task
    /// counts too; of several, the highest task ID. All `None` with the extension off.
    fn published_by(
        &self,
        pulls: Vec<PullRequestRef>,
    ) -> BoxFuture<'_, HostResult<Vec<Option<PublishingTask>>>>;
}
