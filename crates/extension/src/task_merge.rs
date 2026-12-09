//! Typed services shared by task review and merge-queue drivers.

use futures::future::BoxFuture;
use orbit_proto::instance_check::Commit;

use crate::{Host, HostResult, OperationFacts};

/// The Project and source branch reserved for a provisioned task.
#[derive(Debug, PartialEq, Eq)]
pub struct TaskBranch {
    /// The Project that owns the task.
    pub project: i64,
    /// The branch provisioned for the task.
    pub name: String,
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
}

/// The Gateway-internal entry point for requesting a task PR's queue admission.
pub trait TaskMergeQueue: Send + Sync + 'static {
    /// Starts a `tasks.pr_merge` Operation. Its success means GitHub accepted the enqueue.
    fn start(&self, task: i64, pull_request: u64) -> BoxFuture<'_, HostResult<OperationFacts>>;
}
