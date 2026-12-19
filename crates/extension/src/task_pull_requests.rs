//! The Tasks extension's own reaction to its pull requests (`task/publish-and-merge`), reached from every verified
//! GitHub delivery whether or not the Factory extension is on.

use chrono::{DateTime, Utc};
use futures::future::BoxFuture;
use orbit_proto::instance_check::Commit;

use crate::HostResult;

/// Pull request events the Tasks extension owns.
pub trait TaskPullRequests: Send + Sync + 'static {
    /// Pull request `number` in Project `project`'s repository closed as merged into `base` (the delivery's base
    /// branch, when it names one) at `merged_at`, with `head` as its merged head when known. The open task that
    /// published it records the merge and ends, whoever merged it and whatever its merged head, when `base` is the
    /// Project's default branch. A task still at work ends too when `head` is its recorded publication; otherwise its
    /// merge is held. Answers how many tasks it matched; a delivery repeated after the end matches none.
    ///
    /// `merge_commit_sha` is the commit GitHub's merge created on `base`, when the delivery names it. The task records
    /// it with the merge so a later live release containing it can verify the task deployed; a task merged without it
    /// is never verified.
    fn merged(
        &self,
        project: i64,
        number: u64,
        base: Option<String>,
        head: Option<Commit>,
        merge_commit_sha: Option<String>,
        merged_at: DateTime<Utc>,
    ) -> BoxFuture<'_, HostResult<usize>>;
}
