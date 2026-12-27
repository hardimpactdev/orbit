//! Typed task admission and lifecycle notifications for Hub extensions.

use futures::future::BoxFuture;

use crate::{Host, HostResult};

/// A system-authored task with a review objective and proof in its brief.
#[derive(Debug)]
pub struct ReadyTaskGroup {
    /// The title shown on the Tasks board.
    pub title: String,
    /// The task brief, subject to the normal todo readiness contract.
    pub brief: String,
    /// What the reviewer must verify before approving the task.
    pub review: &'static str,
    /// Everything the task covers, one line each, when it covers a list. The implementer and the reviewer get it with
    /// the objective, which has no length limit like the brief's.
    pub items: Vec<String>,
}

/// Admission and completion facts owned by the Tasks extension.
pub trait TaskGroups: Send + Sync + 'static {
    /// Creates a todo task group inside the caller's SQLite transaction.
    fn create_ready(&self, project: i64, draft: ReadyTaskGroup) -> BoxFuture<'_, HostResult<i64>>;

    /// The first of the given tasks that has not ended. A failed or deleted task is not open.
    fn first_open<'a>(&'a self, tasks: &'a [i64]) -> BoxFuture<'a, HostResult<Option<i64>>>;

    /// Whether all the given groups have been completed or cancelled.
    fn all_finished<'a>(&'a self, tasks: &'a [i64]) -> BoxFuture<'a, HostResult<bool>>;
}

/// Receives task group end notifications after their SQLite transaction commits.
pub trait TaskGroupFinished: Send + Sync + 'static {
    /// The Project's task group state changed. Read the current state from Tasks.
    fn task_group_finished<'a>(
        &'a self,
        host: &'a dyn Host,
        project: i64,
    ) -> BoxFuture<'a, HostResult<()>>;
}
