//! The Tasks extension's own reaction to its pull requests (`task/publish-and-merge`), reached from every verified
//! GitHub delivery whether or not the Factory extension is on.

use chrono::{DateTime, Utc};
use futures::future::BoxFuture;

use crate::HostResult;

/// Pull request events the Tasks extension owns.
pub trait TaskPullRequests: Send + Sync + 'static {
    /// Pull request `number` in Project `project`'s repository closed as merged into `base` (the delivery's base
    /// branch, when it names one) at `merged_at`. The open task that published it records the merge and ends, whoever
    /// merged it and whatever its merged head, when `base` is the Project's default branch. Answers how many tasks it
    /// matched; a delivery repeated after the end matches none.
    fn merged(
        &self,
        project: i64,
        number: u64,
        base: Option<String>,
        merged_at: DateTime<Utc>,
    ) -> BoxFuture<'_, HostResult<usize>>;
}
