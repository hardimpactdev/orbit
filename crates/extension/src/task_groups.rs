//! Typed task admission and lifecycle notifications for Hub extensions.

use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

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

/// An Instance that already holds the work a new task goes on with: an active restricted Linux copy on its own branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedInstance {
    /// Its ID.
    pub instance: i64,
    /// Its name, which is also its branch.
    pub name: String,
    /// The commit its checkout started from, not the one it is at.
    pub base_commit: String,
}

/// The task a Project schedule creates on each run, as [`TaskGroups::check_scheduled`] admitted it. Its values keep the
/// form `task:create` takes, and each run checks them again.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScheduledTask {
    /// The title of each task.
    pub title: String,
    /// The brief of each task, ready for `todo`.
    pub brief: String,
    /// The objectives in position order.
    pub objectives: Vec<Value>,
    /// The macOS runner of each task. `None` takes the Project's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runner: Option<Value>,
    /// Changes the work must not make.
    #[serde(default)]
    pub excluded_changes: Vec<String>,
    /// Always `autopilot`, whatever a saved Project schedule says.
    #[serde(skip_deserializing, default = "autopilot")]
    pub mode: String,
}

fn autopilot() -> String {
    "autopilot".to_owned()
}

/// How a task ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[expect(
    clippy::exhaustive_enums,
    reason = "the Hub ends a run for every way a task can end"
)]
pub enum TaskEnd {
    /// Its work is done.
    Completed,
    /// It failed.
    Failed,
    /// It was cancelled.
    Cancelled,
    /// It was deleted before it started.
    Deleted,
}

/// Admission and completion facts owned by the Tasks extension.
pub trait TaskGroups: Send + Sync + 'static {
    /// Creates a todo task group inside the caller's SQLite transaction.
    fn create_ready(&self, project: i64, draft: ReadyTaskGroup) -> BoxFuture<'_, HostResult<i64>>;

    /// Creates the autopilot task that goes on in `prepared`, inside the caller's SQLite transaction: it is bound to that
    /// Instance, with its first turn queued, so nothing clones, resets or cleans the checkout. The turn goes out once the
    /// transaction commits. The task names Project schedule run `run` in its source link, and owns the Instance from then
    /// on: its end destroys it. Refuses an Instance that is no such copy, or that another task names.
    fn create_ready_with_instance<'a>(
        &'a self,
        project: i64,
        run: &'a str,
        draft: ReadyTaskGroup,
        prepared: &'a PreparedInstance,
    ) -> BoxFuture<'a, HostResult<i64>>;

    /// The first of the given tasks that has not ended. A failed or deleted task is not open.
    fn first_open<'a>(&'a self, tasks: &'a [i64]) -> BoxFuture<'a, HostResult<Option<i64>>>;

    /// Whether all the given groups have been completed or cancelled.
    fn all_finished<'a>(&'a self, tasks: &'a [i64]) -> BoxFuture<'a, HostResult<bool>>;

    /// Checks the task a Project schedule of `project` describes with the rules of a `task:create` in `todo`. A refusal
    /// repeats no credential.
    fn check_scheduled<'a>(
        &'a self,
        project: i64,
        fields: &'a Map<String, Value>,
    ) -> BoxFuture<'a, HostResult<ScheduledTask>>;

    /// Creates the todo task of Project schedule run `run` inside the caller's SQLite transaction. The task names the run
    /// in its source link, by which [`Self::scheduled`] finds it. A refusal repeats no credential.
    fn create_scheduled<'a>(
        &'a self,
        project: i64,
        run: &'a str,
        task: &'a ScheduledTask,
    ) -> BoxFuture<'a, HostResult<i64>>;

    /// The task of `project` that [`Self::create_scheduled`] made for `run`.
    fn scheduled<'a>(
        &'a self,
        project: i64,
        run: &'a str,
    ) -> BoxFuture<'a, HostResult<Option<i64>>>;

    /// Whether a task names Instance `instance`, or reserved `name` for its own. Such an Instance is the task's.
    fn names_instance<'a>(
        &'a self,
        name: &'a str,
        instance: i64,
    ) -> BoxFuture<'a, HostResult<bool>>;

    /// How the task ended; `None` while it is open.
    fn ended(&self, task: i64) -> BoxFuture<'_, HostResult<Option<TaskEnd>>>;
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
