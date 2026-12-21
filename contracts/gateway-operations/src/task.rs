//! Additional facts on top-level task reads. Lifecycle, attention and todo readiness
//! retain their existing fields on the task.

use serde::{Deserialize, Serialize};

/// Read-only snapshot for Hub. Commands recheck admission when invoked.
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct HubTaskState {
    /// Last recorded power, independent of setup and Node presence.
    pub power: TaskPower,
    /// Whether Instance creation finished successfully.
    pub setup: TaskSetup,
    /// A current Station binding for the task's persisted agent conversations.
    pub station: TaskStation,
    /// The task instance's situation, including a task wake in progress. Independent of the task's lifecycle, power,
    /// setup and Station: `waking` is a task wake only, never another Operation that holds the task instance.
    pub instance_state: TaskInstanceState,
    /// The ID of the verified task instance that `instance_state` describes, otherwise null: unassigned, missing or
    /// unknown, and a copy still being created or that failed before the task recorded it. Send it with task:wake, which
    /// refuses a task instance that was replaced since.
    pub instance_id: Option<i64>,
    /// Admitted transitions. An empty list grants nothing.
    pub available_actions: Vec<TaskAction>,
    /// The open pull request's head while `request_changes` is offered, otherwise null. Send it as `head_sha` with
    /// task:request-changes, which refuses a head that moved since.
    pub head_sha: Option<String>,
    /// Deprecated: send `head_sha` instead. The current verified approval while `request_changes` is offered, otherwise
    /// null. task:request-changes ignores it.
    pub review_approval_id: Option<String>,
}

/// Power of the reserved Instance.
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema), schemars(inline))]
pub enum TaskPower {
    /// No reliable Instance record.
    #[default]
    Unknown,
    /// The Instance is awake.
    Awake,
    /// The Instance is asleep.
    Asleep,
}

/// Setup of the reserved Instance.
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema), schemars(inline))]
pub enum TaskSetup {
    /// No reliable setup record.
    #[default]
    Unknown,
    /// Creation has finished.
    Ready,
    /// Creation is pending, failed or the Instance is being removed.
    NotReady,
}

/// Station availability according to Gateway records. No session is acquired.
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema), schemars(inline))]
pub enum TaskStation {
    /// Missing, stale or mismatched evidence.
    #[default]
    Unknown,
    /// Power or setup prevents access.
    Unavailable,
    /// Online Node, ready Instance and matching Conn environment.
    Usable,
}

/// What a top-level task's task instance is doing, from the Gateway's records only. A read never wakes it.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema), schemars(inline))]
pub enum TaskInstanceState {
    /// The task never reserved a task instance: `backlog`, or `todo` before a start or while the start waits.
    Unassigned,
    /// The task reserved its task instance and creation has not finished.
    Creating,
    /// Active and asleep, with no task wake requested or running.
    Asleep,
    /// A task wake is requested or its `tasks.wake` Operation runs, whether a step or `task:wake` asked for it.
    Waking,
    /// Active and awake. It can still be waiting for setup or Station.
    Awake,
    /// Creating the task instance failed.
    Failed,
    /// The task instance is being destroyed.
    Removing,
    /// The task's binding names an Instance that no longer exists.
    Missing,
    /// Unreadable or mismatched records, an ended task, or a caller without Gateway access.
    #[default]
    Unknown,
}

/// Transitions offered by the task read.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema), schemars(inline))]
pub enum TaskAction {
    /// Move a ready backlog task to todo with task:update.
    MoveToTodo,
    /// Start or retry the task.
    Start,
    /// Complete reviewed work.
    Complete,
    /// Cancel the task.
    Cancel,
    /// Send an approved task back for one round with task:request-changes: a fixup round on its open pull request.
    RequestChanges,
    /// Wake the sleeping task instance with task:wake, without starting or advancing the task.
    Wake,
}
