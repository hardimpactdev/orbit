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
    /// Admitted transitions. An empty list grants nothing.
    pub available_actions: Vec<TaskAction>,
    /// The current verified approval while `request_changes` is offered, otherwise null. Opaque and unique to each
    /// approval, never derived from its commit: a new approval of the same commit has a new identifier.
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
    /// Send an approved task held before publication back for one correction round with task:request-changes.
    RequestChanges,
}
