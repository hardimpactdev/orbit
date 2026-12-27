//! Additional facts on top-level task reads. Lifecycle, attention and todo readiness
//! retain their existing fields on the task.

use serde::{Deserialize, Serialize};

/// Top-level tasks matching the Project, mode and attention filters before lane, status and pagination.
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct TaskLaneCounts {
    /// Tasks in preparation.
    pub backlog: i64,
    /// Todo and reserved tasks.
    pub todo: i64,
    /// Running, reviewing, settling and waiting for review.
    pub in_progress: i64,
    /// Completed, failed and cancelled tasks.
    pub done: i64,
}

/// Historical subtasks of a task. Running includes reviewing. Total includes every status.
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct SubtaskCounts {
    /// All subtasks.
    pub total: i64,
    /// Subtasks awaiting a start.
    pub todo: i64,
    /// Running or reviewing subtasks.
    pub running: i64,
    /// Completed subtasks.
    pub completed: i64,
    /// Failed subtasks.
    pub failed: i64,
    /// Cancelled subtasks.
    pub cancelled: i64,
}

/// Read-only snapshot for Hub. Commands recheck admission when invoked.
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct HubTaskState {
    /// Last recorded power, independent of setup and Node presence.
    pub power: TaskPower,
    /// Whether Instance creation finished successfully.
    pub setup: TaskSetup,
    /// A current Conn Server binding for the task's persisted agent conversations.
    pub conn_server: TaskConnServer,
    /// The task instance's situation, including a task wake in progress. Independent of the task's lifecycle, power,
    /// setup and Conn Server: `waking` is a task wake only, never another Operation that holds the task instance.
    pub instance_state: TaskInstanceState,
    /// The ID of the verified task instance that `instance_state` describes, otherwise null: unassigned, missing or
    /// unknown, and a copy still being created or that failed before the task recorded it. Send it with task:wake, which
    /// refuses a task instance that was replaced since.
    pub instance_id: Option<i64>,
    /// Admitted transitions. Move to todo and first start check the mechanical todo contract independently of optional brief review. An empty list grants nothing.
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

/// Conn Server availability according to Hub records. No session is acquired.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema), schemars(inline))]
pub enum TaskConnServer {
    /// Missing, stale or mismatched evidence.
    #[default]
    Unknown,
    /// Power or setup prevents access.
    Unavailable,
    /// Online Node, ready Instance and matching Conn environment.
    Usable,
}

/// What a top-level task's task instance is doing, from the Hub's records only. A read never wakes it.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema), schemars(inline))]
pub enum TaskInstanceState {
    /// No task Instance is assigned. A requested start can wait for blockers or capacity before provisioning reserves it.
    Unassigned,
    /// The task reserved its task instance and creation has not finished.
    Creating,
    /// Active and asleep, with no task wake requested or running.
    Asleep,
    /// A task wake is requested or its `tasks.wake` Operation runs, whether a step or `task:wake` asked for it.
    Waking,
    /// Active and awake. It can still be waiting for setup or Conn Server.
    Awake,
    /// Creating the task instance failed.
    Failed,
    /// The task instance is being destroyed.
    Removing,
    /// The task's binding names an Instance that no longer exists.
    Missing,
    /// Unreadable or mismatched records, an ended task, or a caller without Hub access.
    #[default]
    Unknown,
}

/// Transitions offered by the task read.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema), schemars(inline))]
pub enum TaskAction {
    /// Move a backlog task to todo after the structural, evidence and runner checks. Brief review is optional.
    MoveToTodo,
    /// Start or retry the task. First start rechecks the current todo contract independently of brief verdicts.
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

/// One published revision of a top-level task, on `GET /api/v1/tasks/{task}` only: the first publication, a
/// correction round or a conflict round that put a new commit on the task's pull request. Read from the Hub's
/// records only, so it never asks GitHub and never wakes the task instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct TaskDeliveryRevision {
    /// The revision's number, from 1 for the first published revision, oldest first.
    pub revision: u32,
    /// The published commit, lowercase hex.
    pub commit: String,
    /// When this revision was published (RFC 3339).
    pub published_at: String,
    /// Whether this is the latest published revision. Only the latest has a live pull request, queue, merge,
    /// deployment, verification or preview.
    pub current: bool,
    /// Each delivery stage of this revision. Every stage is always present; one that does not apply says
    /// `not_applicable`.
    pub stages: DeliveryStages,
}

/// The delivery stages of one published revision. A merged pull request or a missing preview never implies a
/// deployment or its verification: each has its own recorded state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema), schemars(inline))]
pub struct DeliveryStages {
    /// The latest independent review verdict for this exact commit: `passed` (approved), `failed` (changes requested), `blocked`, or
    /// `not_applicable` when none was recorded.
    pub review: DeliveryStage,
    /// The commit's checks: a red GitHub check recorded on the current head is `failed`; otherwise the latest check
    /// the Hub ran on the delivered commit (`passed`, `failed`, or `pending` while unverified).
    pub checks: DeliveryStage,
    /// What was seen of the running app at this commit. An interactive task's live private preview is `active` with its
    /// `url`. An automated Linux delivery is `verified` once every captured view has its screenshot, `unverified` without
    /// that proof, `infra_unavailable` when the browser or the app could not run, and `not_applicable` when its diff
    /// touches no web view. `detail` says why and `url` opens the revision's evidence. It is informational: missing proof
    /// holds nothing. Never taken over from another commit. Every other task is `not_applicable`.
    pub preview: DeliveryStage,
    /// The pull request: `active` while open, `passed` once merged, `failed` when closed unmerged or the task was
    /// cancelled, and `superseded` for an earlier revision.
    pub pr: DeliveryStage,
    /// The merge queue: `pending`, `blocked` by a dequeue or an admission refusal, `passed` once merged, and
    /// `not_applicable` when the Project has `auto_merge` off or the task was cancelled.
    pub queue: DeliveryStage,
    /// The merge: `pending` until merged, then `passed` with the merge commit as `detail`.
    pub merge: DeliveryStage,
    /// The deployment of the merge commit: `pending` until a deployment outcome is recorded (also when the Project
    /// has no production Instance), `passed` when verified, `failed` when failed or rolled back. `not_applicable` for
    /// an earlier revision, a cancelled task, or a merge recorded without its merge commit.
    pub deployment: DeliveryStage,
    /// The verification of the deployed release: `passed` only when a verified deployment settled, `failed` when it
    /// failed or was rolled back, otherwise `pending`; `not_applicable` as for `deployment`.
    pub verification: DeliveryStage,
}

/// One delivery stage of a published revision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema), schemars(inline))]
pub struct DeliveryStage {
    /// The stage's state.
    pub state: DeliveryStageState,
    /// A short recorded fact about the state, such as a failed check's name or the merge commit, otherwise null.
    pub detail: Option<String>,
    /// A link for the stage, such as the pull request or the preview, otherwise null.
    pub url: Option<String>,
    /// When the stage reached its state (RFC 3339), when recorded, otherwise null.
    pub at: Option<String>,
}

/// The state of a delivery stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema), schemars(inline))]
pub enum DeliveryStageState {
    /// The stage finished successfully.
    Passed,
    /// The stage is live now, such as an open pull request or a running preview.
    Active,
    /// The stage has not happened yet.
    Pending,
    /// The stage failed.
    Failed,
    /// The stage cannot go on until something changes.
    Blocked,
    /// A later revision replaced this one.
    Superseded,
    /// The stage does not apply to this revision.
    NotApplicable,
    /// Only `preview`: the running app was seen at this commit, and every screenshot is kept.
    Verified,
    /// Only `preview`: no complete proof that anyone saw the running app at this commit.
    Unverified,
    /// Only `preview`: the browser runtime, the app or a service it needs was not there.
    InfraUnavailable,
}

/// One ordered acceptance criterion. Every new task requires a nonempty list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct TaskObjective {
    /// Stable slug used in delivery and review evidence.
    pub id: String,
    /// Unique positive ordering key within the task.
    pub position: u32,
    /// Outcome to assess.
    pub title: String,
    /// Descriptive label only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub area: Option<String>,
    /// Command to run in the task Instance on each candidate check.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verify_command: Option<String>,
    /// Repository-relative working directory without parent segments. Requires verify_command.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub directory: Option<String>,
    /// Wait for settled hosted CI on this candidate before independent review.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub requires_hosted_ci: bool,
    /// Instructions for independent review.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verify_note: Option<String>,
    /// The implementer reported this objective in an accepted delivery. Independent review is still required.
    #[serde(default)]
    pub checked: bool,
}

/// Verdict of one objective command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub enum ObjectiveStatus {
    /// Exited successfully.
    Passed,
    /// Exited with a nonzero status.
    Failed,
}

impl ObjectiveStatus {
    /// Interpret a shell exit code.
    pub fn from_exit(code: i64) -> Self {
        if code == 0 {
            Self::Passed
        } else {
            Self::Failed
        }
    }
}

/// Evidence for one command, in objective position order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
pub struct ObjectiveResult {
    /// Saved objective ID.
    pub id: String,
    /// Verdict of this command alone.
    pub status: ObjectiveStatus,
    /// Shell exit code.
    pub exit_code: i64,
    /// Bounded, redacted tail of combined stdout and stderr.
    pub output: String,
    /// Elapsed time in seconds.
    pub seconds: f64,
}
