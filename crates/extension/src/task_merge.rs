//! Typed services shared by task review and merge-queue drivers.

use futures::future::BoxFuture;
use orbit_proto::instance_check::{Commit, MergeRound};

use crate::{Host, HostResult, OperationFacts, TaskPullRequest};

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

    /// Finds a top-level task and its Gateway-recorded pull request, if any.
    fn merge_target(&self, task: i64) -> BoxFuture<'_, HostResult<Option<TaskMergeTarget>>>;

    /// Prepares the task Instance and starts a fresh implementer turn while the caller owns the task lock.
    fn start_merge_round<'a>(
        &'a self,
        host: &'a dyn Host,
        task: i64,
        round: MergeRound,
    ) -> BoxFuture<'a, HostResult<()>>;
}

/// The Gateway-internal entry point for requesting a task PR's queue admission.
pub trait TaskMergeQueue: Send + Sync + 'static {
    /// Starts a `tasks.pr_merge` Operation. Its success means GitHub accepted the enqueue.
    fn start(&self, task: i64, pull_request: u64) -> BoxFuture<'_, HostResult<OperationFacts>>;

    /// Starts a `tasks.dependency_merge` Operation for a complete group in dependency order.
    /// Each invocation skips the confirmed merged prefix and acts on at most one PR.
    /// Invoke again on a relevant GitHub event to advance the group.
    fn start_dependency_merge(&self, tasks: Vec<i64>) -> BoxFuture<'_, HostResult<OperationFacts>>;
}
