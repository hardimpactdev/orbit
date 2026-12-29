//! The tasks Orbit tracks, as Conn reads them (Orbit's Conn Tasks read contract v1).
//!
//! Port of `packages/client-runtime/src/orbitHub/tasks.ts` and `tasksWire.ts`. Field names
//! match the Hub's snake_case JSON. Orbit owns tasks; Conn Server owns conversations.
//!
//! Decoding is forgiving the way Conn's is: a list row off the contract hides that task, not the
//! page; an unknown subtask or agent literal degrades that item to `Unknown`; an insights number
//! Orbit leaves out or changes becomes `None` (a dash), never zero.
//!
//! A task detail read is forgiving the same way. An optional object, list or number that is null,
//! missing or of an unknown literal falls back to a neutral value (see [`lenient_enum`] and
//! [`null_default`]); only a field the page cannot do without fails the read, and the error names
//! it by path (`execution.implementer_mode`).

use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, json};

/// A task's status. A list row with any other status is skipped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    Backlog,
    Todo,
    Reserved,
    Running,
    Reviewing,
    Settling,
    WaitingForReview,
    Completed,
    Failed,
    Cancelled,
}

impl TaskStatus {
    /// The wire name, such as `waiting_for_review`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Backlog => "backlog",
            Self::Todo => "todo",
            Self::Reserved => "reserved",
            Self::Running => "running",
            Self::Reviewing => "reviewing",
            Self::Settling => "settling",
            Self::WaitingForReview => "waiting_for_review",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

/// A subtask's status; `Unknown` is a status this contract version does not name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubtaskStatus {
    Todo,
    Reserved,
    Running,
    Reviewing,
    Completed,
    Failed,
    Cancelled,
    #[serde(other)]
    Unknown,
}

/// `Question`: an agent waits for an answer. The others come from Orbit's assistance fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttentionKind {
    Question,
    Failure,
    Direction,
    Observation,
    RemovalFailure,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskAttention {
    pub kind: AttentionKind,
    pub question: Option<String>,
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
}

/// `None` is unknown, never zero.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct TaskMetrics {
    /// Wall clock across every attempt and wait, up to now while it runs.
    #[serde(default, deserialize_with = "lenient_number")]
    pub duration_ms: Option<f64>,
    #[serde(default, deserialize_with = "lenient_number")]
    pub tokens: Option<f64>,
    /// Task: the branch's diff against the default branch at the last report. Subtask: always `None`.
    #[serde(default, deserialize_with = "lenient_number")]
    pub lines_added: Option<f64>,
    #[serde(default, deserialize_with = "lenient_number")]
    pub lines_deleted: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskProject {
    pub id: i64,
    pub slug: String,
    pub name: String,
    #[serde(default)]
    pub code: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PowerState {
    Running,
    Stopped,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskNode {
    pub id: i64,
    pub name: String,
}

/// Power of the task's reserved Instance as reported by Hub.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskPower {
    /// The Instance is awake.
    Awake,
    /// The Instance is asleep.
    Asleep,
    /// No reliable Instance record, or an unrecognised value.
    #[default]
    #[serde(other)]
    Unknown,
}

/// Setup of the task's reserved Instance as reported by Hub.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskSetup {
    /// Creation has finished.
    Ready,
    /// Creation is pending, failed, or the Instance is being removed.
    NotReady,
    /// No reliable setup record, or an unrecognised value.
    #[default]
    #[serde(other)]
    Unknown,
}

/// Conn Server availability for the task's persisted conversations according to Hub.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskConnServer {
    /// Power or setup prevents access.
    Unavailable,
    /// Online Node, ready Instance, and matching Conn environment.
    Usable,
    /// Missing, stale, mismatched, or unrecognised evidence.
    #[default]
    #[serde(other)]
    Unknown,
}

/// Recognised lifecycle transitions offered by Hub on a task read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskAction {
    /// Move a ready backlog task to todo.
    MoveToTodo,
    /// Start or retry the task.
    Start,
    /// Complete reviewed work.
    Complete,
    /// Cancel the task.
    Cancel,
    /// Send an approved task held before publication back for one correction round.
    RequestChanges,
}

/// Authoritative read-only Hub snapshot for a task.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubTaskState {
    #[serde(default, deserialize_with = "lenient_default")]
    pub power: TaskPower,
    #[serde(default, deserialize_with = "lenient_default")]
    pub setup: TaskSetup,
    /// Whether the task's Conn Server is usable.
    #[serde(default, deserialize_with = "lenient_default")]
    pub conn_server: TaskConnServer,
    /// Hub's admitted transitions in Hub order. An empty list grants nothing.
    #[serde(default, deserialize_with = "lenient_actions")]
    pub available_actions: Vec<TaskAction>,
    /// The current verified approval while Hub offers `request_changes`, exactly as Hub sent it.
    /// `None` when Hub sent null, omitted it, or sent a non-string.
    #[serde(default, deserialize_with = "lenient_default")]
    pub review_approval_id: Option<String>,
}

impl HubTaskState {
    /// Whether Hub confirmed the task's Instance is awake, setup is ready, and Conn Server is usable.
    #[must_use]
    pub fn is_conn_server_ready(&self) -> bool {
        self.power == TaskPower::Awake
            && self.setup == TaskSetup::Ready
            && self.conn_server == TaskConnServer::Usable
    }
}

/// One reason a backlog task cannot move to todo yet, as reported by Hub.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskReadinessIssue {
    pub code: String,
    pub message: String,
}

/// Whether a backlog task meets the Hub todo brief contract, and any blocking issues.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskTodoReadiness {
    pub ready: bool,
    #[serde(default, deserialize_with = "null_default")]
    pub issues: Vec<TaskReadinessIssue>,
}

/// Why a requested task start is waiting in Hub (for example a seed refresh or VM queue).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskStartWaiting {
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskWorkspace {
    pub instance_id: i64,
    pub name: String,
    /// The Instance status; `removing` and `removed` mean the copy is disposed.
    pub status: String,
    #[serde(default, deserialize_with = "lenient_enum")]
    pub power_state: Option<PowerState>,
    pub node: Option<TaskNode>,
    #[serde(default)]
    pub branch: Option<String>,
    /// `None` when the copy has no registered server, or the caller has no access to its Node.
    #[serde(default)]
    pub conn_environment_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PullRequestState {
    Open,
    Merged,
    Closed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskPullRequest {
    pub number: i64,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    #[serde(default)]
    pub state: Option<PullRequestState>,
    /// `None` when the Hub has not observed the pull request, or predates the field.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "lenient_enum"
    )]
    pub is_draft: Option<bool>,
    /// `Some(false)` only when it is known to be in no merge queue. `None` also while the Hub cannot tell.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "lenient_enum"
    )]
    pub in_merge_queue: Option<bool>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SubtaskCounts {
    pub total: i64,
    pub todo: i64,
    pub running: i64,
    pub completed: i64,
    pub failed: i64,
    pub cancelled: i64,
}

/// The changed lines a task card shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskLineDiff {
    pub additions: u64,
    pub deletions: u64,
}

/// One row of `GET /api/v1/tasks` (or legacy `GET /conn/tasks`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskSummary {
    pub id: i64,
    pub title: String,
    pub status: TaskStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance_id: Option<i64>,
    #[serde(default, deserialize_with = "lenient_bool")]
    pub needs_attention: bool,
    #[serde(default)]
    pub attention: Option<TaskAttention>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "lenient_todo_readiness"
    )]
    pub todo_readiness: Option<TaskTodoReadiness>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "lenient_start_waiting"
    )]
    pub start_waiting: Option<TaskStartWaiting>,
    /// When Save and start (or a later start) asked for this task to start, while it waits in
    /// Backlog or Todo for its Instance. `None` when no start is pending, or the Hub predates it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "lenient_enum"
    )]
    pub start_requested_at: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "lenient_enum"
    )]
    pub started_at: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "lenient_hub_state"
    )]
    pub hub: Option<HubTaskState>,
    pub project: TaskProject,
    /// `None` before the task starts, after its copy was removed, or when inventory is absent.
    #[serde(default)]
    pub workspace: Option<TaskWorkspace>,
    #[serde(default)]
    pub pull_request: Option<TaskPullRequest>,
    /// What the task's agents used so far, live while a turn runs. `None` is unknown, never zero.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "lenient_enum"
    )]
    pub tokens: Option<u64>,
    /// The observed pull request's lines, before that what the task changed in its checkout. `None` is unknown.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "lenient_enum"
    )]
    pub line_diff: Option<TaskLineDiff>,
    #[serde(default, deserialize_with = "null_default")]
    pub subtask_counts: SubtaskCounts,
    #[serde(default, deserialize_with = "null_default")]
    pub created_at: String,
    #[serde(default, deserialize_with = "null_default")]
    pub updated_at: String,
    #[serde(default)]
    pub last_activity_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Deliverable {
    pub id: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub description: String,
    /// Type-specific fields such as the path, command, or test paths.
    #[serde(flatten)]
    pub details: serde_json::Map<String, Value>,
}

/// One subtask. Its metrics never carry lines: Orbit records no per-subtask line delta.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(from = "RawSubtask")]
pub struct Subtask {
    pub id: i64,
    pub position: i64,
    pub title: String,
    pub brief: String,
    pub deliverables: Vec<Deliverable>,
    pub status: SubtaskStatus,
    pub attention: Option<TaskAttention>,
    /// Orbit's agent record id, matching a [`TaskAgent::id`].
    pub current_implementer_agent_id: Option<i64>,
    pub metrics: TaskMetrics,
}

#[derive(Deserialize)]
struct RawSubtask {
    id: i64,
    position: i64,
    title: String,
    #[serde(default, deserialize_with = "null_default")]
    brief: String,
    #[serde(default, deserialize_with = "null_default")]
    deliverables: Vec<Deliverable>,
    status: SubtaskStatus,
    #[serde(default)]
    attention: Value,
    #[serde(default)]
    current_implementer_agent_id: Option<i64>,
    #[serde(default, deserialize_with = "null_default")]
    metrics: TaskMetrics,
}

impl From<RawSubtask> for Subtask {
    fn from(raw: RawSubtask) -> Self {
        // Unknown attention leaves the brief readable, with an unknown subtask state.
        let attention = serde_json::from_value::<Option<TaskAttention>>(raw.attention);
        let status = if attention.is_ok() {
            raw.status
        } else {
            SubtaskStatus::Unknown
        };
        Self {
            id: raw.id,
            position: raw.position,
            title: raw.title,
            brief: raw.brief,
            deliverables: raw.deliverables,
            status,
            attention: attention.ok().flatten(),
            current_implementer_agent_id: raw.current_implementer_agent_id,
            metrics: TaskMetrics {
                lines_added: None,
                lines_deleted: None,
                ..raw.metrics
            },
        }
    }
}

/// A Conn conversation, by its canonical server and thread.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ConversationRef {
    pub environment_id: String,
    pub thread_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentRole {
    Implementer,
    Reviewer,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentState {
    Idle,
    Working,
    AskingForInput,
    /// The agent waits for a person to approve an action it asked to take.
    AwaitingApproval,
    Stopped,
    Done,
    Failed,
    #[serde(other)]
    Unknown,
}

impl AgentState {
    /// Waiting on a person: asking for input or awaiting approval.
    #[must_use]
    pub fn needs_attention(self) -> bool {
        matches!(self, Self::AskingForInput | Self::AwaitingApproval)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskAgent {
    /// Orbit's agent-thread record id. Never a Conn thread id.
    pub id: i64,
    pub role: AgentRole,
    #[serde(default, deserialize_with = "null_default")]
    pub subtask_ids: Vec<i64>,
    /// False for earlier attempts.
    #[serde(default, deserialize_with = "null_default")]
    pub current: bool,
    /// Counts per role and subtask, from 1.
    #[serde(default = "first_attempt", deserialize_with = "attempt")]
    pub attempt: i64,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    /// `None` before Orbit's first observation.
    #[serde(default)]
    pub state: Option<AgentState>,
    #[serde(default, deserialize_with = "null_default")]
    pub needs_input: bool,
    #[serde(default, deserialize_with = "null_default")]
    pub created_at: String,
    #[serde(default)]
    pub observed_at: Option<String>,
    /// The only link to a Conn thread. `None` when the workspace is gone or not reachable.
    #[serde(default)]
    pub conn: Option<ConversationRef>,
}

fn first_attempt() -> i64 {
    1
}

fn attempt<'de, D: Deserializer<'de>>(deserializer: D) -> Result<i64, D::Error> {
    Ok(Option::<i64>::deserialize(deserializer)?.unwrap_or(1))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImplementerMode {
    PerSubtask,
    Shared,
    Task,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskExecution {
    /// A missing, null or unknown mode reads as `Task`: one agent for the whole task.
    #[serde(default = "default_mode", deserialize_with = "implementer_mode")]
    pub implementer_mode: ImplementerMode,
}

impl Default for TaskExecution {
    fn default() -> Self {
        Self {
            implementer_mode: default_mode(),
        }
    }
}

fn default_mode() -> ImplementerMode {
    ImplementerMode::Task
}

fn implementer_mode<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<ImplementerMode, D::Error> {
    Ok(lenient_enum(deserializer)?.unwrap_or_else(default_mode))
}

/// Acceptance criterion from a task read. Hub may add fields independently of proposal validation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskObjective {
    pub id: String,
    pub position: u32,
    pub title: String,
    pub area: Option<String>,
    pub verify_note: Option<String>,
    #[serde(default)]
    pub requires_hosted_ci: bool,
    #[serde(default)]
    pub checked: bool,
}

/// `GET /tasks/{task}`: the row plus brief, objectives and interactive facts.
///
/// Serialized flat; read through [`DetailBody`] and [`TaskSummary`] one after the other, so a
/// failure keeps its field path (`#[serde(flatten)]` would lose it).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TaskDetail {
    #[serde(flatten)]
    pub summary: TaskSummary,
    pub brief: String,
    pub execution: TaskExecution,
    pub metrics: TaskMetrics,
    pub objectives: Vec<TaskObjective>,
    pub subtasks: Vec<Subtask>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub deliverables: Vec<Deliverable>,
    /// Implementers and reviewers, oldest first, current and earlier attempts.
    pub agents: Vec<TaskAgent>,
    /// Hub's interactive facts. Hub sends them only for an interactive task the caller may open.
    #[serde(skip_serializing_if = "TaskInteractive::is_empty")]
    pub interactive: TaskInteractive,
}

/// `interactive` of a task view: what Hub vouches for on an interactive task.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct TaskInteractive {
    /// The task Instance's private route. Present only when Hub found the caller has Hub
    /// access and the route is live on the task's own restricted Instance.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preview: Option<TaskPreview>,
    /// Hub's `interactive.phase`. Absent or non-string reads as `None`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phase: Option<TaskInteractivePhase>,
}

impl TaskInteractive {
    pub fn is_empty(&self) -> bool {
        self.preview.is_none() && self.phase.is_none()
    }
}

/// `interactive.phase`, folded to what a preview route owner needs. Hub reports the live states
/// in detail (`idle`, `working`, `awaiting_approval`, ...); they all read as [`Self::Active`]. A
/// phase this client does not know reads as [`Self::Unknown`] with its text, so a newer Hub
/// never fails the task read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskInteractivePhase {
    /// The workflow has not started.
    Pending,
    /// The interactive session is live.
    Active,
    /// Finish was chosen: the task checks, reviews or delivers.
    Finishing,
    /// The task ended, including a cancelled task.
    Ended,
    Unknown(String),
}

impl TaskInteractivePhase {
    const ACTIVE: [&'static str; 7] = [
        "active",
        "idle",
        "working",
        "awaiting_approval",
        "waiting_for_input",
        "dispatch_failed",
        "turn_failed",
    ];

    #[must_use]
    pub fn parse(raw: &str) -> Self {
        match raw {
            "pending" => Self::Pending,
            "finishing" => Self::Finishing,
            "ended" => Self::Ended,
            live if Self::ACTIVE.contains(&live) => Self::Active,
            other => Self::Unknown(other.to_owned()),
        }
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Pending => "pending",
            Self::Active => "active",
            Self::Finishing => "finishing",
            Self::Ended => "ended",
            Self::Unknown(raw) => raw,
        }
    }

    /// Finish or Cancel was chosen: a preview route the task claimed should be restored.
    #[must_use]
    pub fn is_finishing_or_ended(&self) -> bool {
        matches!(self, Self::Finishing | Self::Ended)
    }
}

impl Serialize for TaskInteractivePhase {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for TaskInteractivePhase {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer).map(|raw| Self::parse(&raw))
    }
}

/// `interactive.preview`: the address Hub built from the task Instance's canonical domain, and
/// the Node that serves it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskPreview {
    pub url: String,
    pub node: String,
}

impl TaskPreview {
    /// The preview when it has the only shape Hub sends: `https://` and a host name, with no
    /// user, port, path, query or fragment, and a named Node. Anything else is refused, so a
    /// tampered or foreign address never reaches a browser tab.
    fn checked(self) -> Option<Self> {
        let parsed = url::Url::parse(&self.url).ok()?;
        let plain = parsed.scheme() == "https"
            && matches!(parsed.host(), Some(url::Host::Domain(host)) if host.contains('.'))
            && parsed.username().is_empty()
            && parsed.password().is_none()
            && parsed.port().is_none()
            && parsed.path() == "/"
            && parsed.query().is_none()
            && parsed.fragment().is_none()
            && !self.url.contains('@');
        let node = !self.node.trim().is_empty();
        (plain && node).then_some(self)
    }
}

impl<'de> Deserialize<'de> for TaskInteractive {
    /// A preview off the contract (wrong types, or an address Hub never builds) reads as absent,
    /// and so does a missing or malformed `interactive`: the rest of the task still decodes.
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        let preview = value
            .get("preview")
            .cloned()
            .and_then(|raw| serde_json::from_value::<TaskPreview>(raw).ok())
            .and_then(TaskPreview::checked);
        let phase = value
            .get("phase")
            .and_then(Value::as_str)
            .map(TaskInteractivePhase::parse);
        Ok(Self { preview, phase })
    }
}

/// Why the app refused to open a task's preview.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PreviewRefusal {
    /// The fresh read answered for another task.
    #[error("Orbit answered for another task.")]
    WrongTask,
    /// The thread asking is not this task's thread.
    #[error("This task belongs to another thread.")]
    NotThisThread,
    /// The fresh read carries no preview: access was withdrawn, the route is down or the task
    /// ended.
    #[error("Orbit no longer offers a preview for this task.")]
    Withdrawn,
    /// The fresh read names another address or Node than the one the user chose.
    #[error("The task's preview changed. Open it again from the task.")]
    Changed,
}

/// What a request to open a task's preview names. It carries no address to open: the address
/// only ever comes from the fresh read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewRequest {
    pub task_id: i64,
    /// The Conn thread whose panel opens the preview.
    pub thread_id: String,
    /// Whether the thread made this task (it holds the task's receipt).
    pub thread_made_task: bool,
    /// The preview the user chose, from an earlier read. Only compared, never opened.
    pub shown: Option<TaskPreview>,
}

/// Checks a request against a task read from `GET /tasks/{id}` just now, and gives the preview
/// to open: always the fresh one, never `request.shown`. `same_environment` tells whether an
/// agent's environment id names the asking thread's environment, so a thread with the same id
/// on another environment is not the task's thread.
pub fn authorize_preview(
    request: &PreviewRequest,
    fresh: &TaskDetail,
    same_environment: impl Fn(&str) -> bool,
) -> Result<TaskPreview, PreviewRefusal> {
    if fresh.summary.id != request.task_id {
        return Err(PreviewRefusal::WrongTask);
    }
    let agent_thread = fresh.agents.iter().any(|agent| {
        agent.conn.as_ref().is_some_and(|conn| {
            conn.thread_id == request.thread_id && same_environment(&conn.environment_id)
        })
    });
    if !agent_thread && !request.thread_made_task {
        return Err(PreviewRefusal::NotThisThread);
    }
    let Some(preview) = fresh.interactive.preview.clone() else {
        return Err(PreviewRefusal::Withdrawn);
    };
    if request
        .shown
        .as_ref()
        .is_some_and(|shown| *shown != preview)
    {
        return Err(PreviewRefusal::Changed);
    }
    Ok(preview)
}

/// The fields of a task detail beyond its list row.
#[derive(Deserialize)]
struct DetailBody {
    #[serde(default, deserialize_with = "null_default")]
    brief: String,
    #[serde(default, deserialize_with = "null_default")]
    execution: TaskExecution,
    #[serde(default, deserialize_with = "null_default")]
    metrics: TaskMetrics,
    #[serde(default, deserialize_with = "null_default")]
    objectives: Vec<TaskObjective>,
    #[serde(default, deserialize_with = "null_default")]
    subtasks: Vec<Subtask>,
    #[serde(default, deserialize_with = "null_default")]
    deliverables: Vec<Deliverable>,
    /// An agent row off the contract is left out, not the page.
    #[serde(default, deserialize_with = "lenient_rows")]
    agents: Vec<TaskAgent>,
    #[serde(default)]
    interactive: TaskInteractive,
}

impl<'de> Deserialize<'de> for TaskDetail {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        decode_detail(&value).map_err(serde::de::Error::custom)
    }
}

/// Adapts the Omega task view to the established board and detail models.
fn normalise_omega_task(value: &Value) -> Value {
    let mut value = value.clone();
    if let Some(attention) = value.get_mut("attention")
        && let Some(obj) = attention.as_object_mut()
        && !obj.contains_key("kind")
        && (obj.contains_key("reason") || obj.contains_key("message") || obj.contains_key("since"))
    {
        let reason = obj.get("reason").and_then(Value::as_str);
        let kind = match reason {
            Some("agent_question") => "question",
            Some("approval") => "direction",
            _ => "failure",
        };
        for key in ["reason", "message", "since"] {
            if let Some(field) = obj.get(key)
                && !field.is_null()
                && !field.is_string()
            {
                obj.insert(key.to_owned(), Value::Null);
            }
        }
        let message = obj.get("message").cloned().unwrap_or(Value::Null);
        obj.insert("kind".to_owned(), json!(kind));
        if kind == "question" {
            obj.insert("question".to_owned(), message);
        }
    }
    if value.get("subtask_counts").is_none()
        && let Some(subtasks) = value["subtasks"].as_array()
    {
        let mut counts = SubtaskCounts::default();
        for row in subtasks {
            counts.total += 1;
            match row["status"].as_str() {
                Some("todo") => counts.todo += 1,
                Some("running" | "reviewing") => counts.running += 1,
                Some("completed") => counts.completed += 1,
                Some("failed") => counts.failed += 1,
                Some("cancelled") => counts.cancelled += 1,
                _ => {}
            }
        }
        value["subtask_counts"] = json!(counts);
    }
    if let Some(project) = value.get_mut("project").filter(|p| p.is_object()) {
        for key in ["name", "slug"] {
            if project[key].is_null() {
                project[key] = json!("");
            }
        }
    }
    value
}

/// The task row of a detail read, with the literals this version does not name set aside: an
/// unknown attention, pull request state or power state reads as absent. A list row with one of
/// them is left out instead; the page it opens still shows the task.
fn normalise_detail(value: &Value) -> Value {
    let mut value = normalise_omega_task(value);
    let unknown = |value: &Value, key: &str, check: fn(Value) -> bool| {
        value
            .get(key)
            .is_some_and(|field| !field.is_null() && !check(field.clone()))
    };
    if unknown(&value, "attention", |v| {
        serde_json::from_value::<TaskAttention>(v).is_ok()
    }) {
        value["attention"] = Value::Null;
    }
    if let Some(pull_request) = value.get_mut("pull_request")
        && unknown(pull_request, "state", |v| {
            serde_json::from_value::<PullRequestState>(v).is_ok()
        })
    {
        pull_request["state"] = Value::Null;
    }
    if let Some(workspace) = value.get_mut("workspace")
        && unknown(workspace, "power_state", |v| {
            serde_json::from_value::<PowerState>(v).is_ok()
        })
    {
        workspace["power_state"] = Value::Null;
    }
    value
}

fn finalize_summary(mut summary: TaskSummary, raw: &Value) -> TaskSummary {
    let explicit_needs_attention = raw.get("needs_attention").is_some_and(|v| !v.is_null());
    if !explicit_needs_attention && summary.attention.is_some() {
        summary.needs_attention = true;
    }
    summary
}

/// Decodes a task object, and names the failing field by its path from the object.
fn decode_detail(value: &Value) -> Result<TaskDetail, String> {
    let value = &normalise_detail(value);
    let failure = |error: serde_path_to_error::Error<serde_json::Error>| {
        let path = error.path().to_string();
        if path == "." {
            error.inner().to_string()
        } else {
            format!("{path}: {}", error.inner())
        }
    };
    let summary: TaskSummary = serde_path_to_error::deserialize(value).map_err(failure)?;
    let summary = finalize_summary(summary, value);
    let mut body: DetailBody = serde_path_to_error::deserialize(value).map_err(failure)?;
    body.objectives.sort_by_key(|objective| objective.position);
    Ok(TaskDetail {
        summary,
        brief: body.brief,
        execution: body.execution,
        metrics: body.metrics,
        objectives: body.objectives,
        subtasks: body.subtasks,
        deliverables: body.deliverables,
        agents: body.agents,
        interactive: body.interactive,
    })
}

impl TaskDetail {
    pub fn implementer_mode(&self) -> ImplementerMode {
        self.execution.implementer_mode
    }
}

/// Board totals before lane selection and pagination.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskLaneCounts {
    pub backlog: u64,
    pub todo: u64,
    pub in_progress: u64,
    pub done: u64,
}

/// One page of the task list.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TasksPage {
    pub tasks: Vec<TaskSummary>,
    /// Rows left out because they did not match the contract, such as an unknown status.
    pub skipped: usize,
    pub next_cursor: Option<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "lenient_enum"
    )]
    pub lane_counts: Option<TaskLaneCounts>,
}

/// The filters of `GET /api/v1/tasks`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TasksListQuery {
    pub view: Option<String>,
    pub lane: Option<String>,
    /// Orbit Project id. Without it the list is every task this Node may read.
    pub project: Option<i64>,
    pub instance: Option<i64>,
    pub status: Option<TaskStatus>,
    pub limit: Option<u32>,
    pub cursor: Option<String>,
}

// ---------------------------------------------------------------------------------------------
// Insights
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum InsightsPeriod {
    #[serde(rename = "24h")]
    Day,
    #[serde(rename = "7d")]
    Week,
    #[serde(rename = "30d")]
    Month,
}

impl InsightsPeriod {
    /// The board's periods, in menu order.
    pub const ALL: [Self; 3] = [Self::Day, Self::Week, Self::Month];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Day => "24h",
            Self::Week => "7d",
            Self::Month => "30d",
        }
    }
}

fn lenient_number<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<f64>, D::Error> {
    let value = Option::<Value>::deserialize(deserializer)?;
    Ok(value
        .as_ref()
        .and_then(Value::as_f64)
        .filter(|n| n.is_finite()))
}

/// A field that may be null or missing reads as its default.
fn null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + Deserialize<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

/// An enum literal this contract version does not name reads as `None`, as does null.
fn lenient_enum<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned,
{
    let value = Option::<Value>::deserialize(deserializer)?;
    Ok(value.and_then(|value| serde_json::from_value(value).ok()))
}

/// A field that may be missing, null, wrong-typed, or an unknown literal reads as its default.
fn lenient_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Default + DeserializeOwned,
{
    let value = Option::<Value>::deserialize(deserializer)?;
    Ok(value
        .and_then(|value| serde_json::from_value(value).ok())
        .unwrap_or_default())
}

/// A boolean field that may be missing, null, or wrong-typed reads as `false`.
fn lenient_bool<'de, D: Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    let value = Option::<Value>::deserialize(deserializer)?;
    Ok(value.as_ref().and_then(Value::as_bool).unwrap_or(false))
}

/// Recognised Hub action literals in wire order, deduplicated; unknown or invalid entries grant nothing.
fn lenient_actions<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<TaskAction>, D::Error> {
    let value = Option::<Value>::deserialize(deserializer)?;
    let Some(items) = value.as_ref().and_then(Value::as_array) else {
        return Ok(Vec::new());
    };
    let mut actions = Vec::with_capacity(items.len());
    for item in items {
        if let Ok(action) = serde_json::from_value::<TaskAction>(item.clone())
            && !actions.contains(&action)
        {
            actions.push(action);
        }
    }
    Ok(actions)
}

/// Decodes the optional `hub` object; absent, null, or non-object values yield `None`.
fn lenient_hub_state<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<HubTaskState>, D::Error> {
    let value = Option::<Value>::deserialize(deserializer)?;
    let Some(value) = value.filter(Value::is_object) else {
        return Ok(None);
    };
    Ok(serde_json::from_value(value).ok())
}

/// Decodes `todo_readiness`; absent, null, or malformed objects yield `None` so invalid data
/// never establishes backlog readiness.
fn lenient_todo_readiness<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<TaskTodoReadiness>, D::Error> {
    let value = Option::<Value>::deserialize(deserializer)?;
    let Some(obj) = value.as_ref().and_then(Value::as_object) else {
        return Ok(None);
    };
    let Some(raw_ready) = obj.get("ready").and_then(Value::as_bool) else {
        return Ok(None);
    };
    let issues = match obj.get("issues") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(rows)) => {
            let mut parsed = Vec::with_capacity(rows.len());
            for row in rows {
                let Ok(issue) = serde_json::from_value::<TaskReadinessIssue>(row.clone()) else {
                    if raw_ready {
                        return Ok(None);
                    }
                    continue;
                };
                parsed.push(issue);
            }
            parsed
        }
        Some(_) => return Ok(None),
    };
    Ok(Some(TaskTodoReadiness {
        ready: raw_ready && issues.is_empty(),
        issues,
    }))
}

/// Decodes `start_waiting`; absent, null, or malformed objects yield `None`.
fn lenient_start_waiting<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<TaskStartWaiting>, D::Error> {
    let value = Option::<Value>::deserialize(deserializer)?;
    let Some(obj) = value.as_ref().and_then(Value::as_object) else {
        return Ok(None);
    };
    let Some(code) = obj
        .get("code")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return Ok(None);
    };
    let Some(message) = obj.get("message").and_then(Value::as_str) else {
        return Ok(None);
    };
    let since = obj
        .get("since")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let position = obj.get("position").and_then(Value::as_i64);
    Ok(Some(TaskStartWaiting {
        code: code.to_owned(),
        message: message.to_owned(),
        since,
        position,
    }))
}

/// A list of rows decoded one by one: a row off the contract is left out, not the whole list.
fn lenient_rows<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: DeserializeOwned,
{
    let rows = Option::<Vec<Value>>::deserialize(deserializer)?.unwrap_or_default();
    Ok(each_row(&rows))
}

/// One period of Orbit's task insights. Every number is `None` when Orbit does not report it;
/// durations and tokens are medians.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct InsightsSummary {
    #[serde(default, deserialize_with = "lenient_number")]
    pub tasks: Option<f64>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "lenient_number"
    )]
    pub completed: Option<f64>,
    #[serde(default, deserialize_with = "lenient_number")]
    pub merged: Option<f64>,
    #[serde(default, deserialize_with = "lenient_number")]
    pub tokens: Option<f64>,
    #[serde(default, deserialize_with = "lenient_number")]
    pub tokens_per_merged_pr: Option<f64>,
    /// Last wait in todo of the tasks that started, without an unresolved blocker. Absent on older Orbits.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "lenient_number"
    )]
    pub unblocked_queue_wait_ms: Option<f64>,
    /// The same waits, with an unresolved `blocked_by`. Absent on older Orbits.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "lenient_number"
    )]
    pub blocked_by_wait_ms: Option<f64>,
    /// Ready to merged.
    #[serde(default, deserialize_with = "lenient_number")]
    pub lead_time_ms: Option<f64>,
    /// Orbit 6041: ready to deployed.
    #[serde(default, deserialize_with = "lenient_number")]
    pub delivery_time_ms: Option<f64>,
    /// Orbit 6041: merged to deployed.
    #[serde(default, deserialize_with = "lenient_number")]
    pub deploy_wait_ms: Option<f64>,
    /// Orbit 6042: PR opened to merged.
    #[serde(default, deserialize_with = "lenient_number")]
    pub pr_merge_wait_ms: Option<f64>,
    #[serde(default, deserialize_with = "lenient_number")]
    pub pr_first_pass: Option<f64>,
    #[serde(default, deserialize_with = "lenient_number")]
    pub wasted_share: Option<f64>,
    #[serde(default, deserialize_with = "lenient_number")]
    pub review_rounds: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InsightsWeek {
    pub week_start: String,
    #[serde(default, deserialize_with = "lenient_number")]
    pub tokens_per_merged_pr: Option<f64>,
}

/// One day (`date`, `YYYY-MM-DD`) or hour (ISO start of the hour) of the period.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct InsightsBucket {
    pub date: String,
    pub merged: f64,
    /// The bucket's own numbers, by the same rules as `current`.
    pub values: InsightsSummary,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct InsightsBreakdownRow {
    pub key: String,
    pub label: String,
    #[serde(default, deserialize_with = "lenient_number")]
    pub tasks: Option<f64>,
    #[serde(default, deserialize_with = "lenient_number")]
    pub merged: Option<f64>,
    /// Orbit Omega: completed tasks, merged or not. Absent on older Orbits.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "lenient_number"
    )]
    pub completed: Option<f64>,
    #[serde(default, deserialize_with = "lenient_number")]
    pub tokens_per_merged_pr: Option<f64>,
    #[serde(default, deserialize_with = "lenient_number")]
    pub lead_time_ms: Option<f64>,
}

/// `GET /api/v1/task-insights`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TaskInsights {
    pub period: InsightsPeriod,
    pub current: InsightsSummary,
    pub previous: InsightsSummary,
    /// The last 12 weeks, oldest first, whatever the period.
    pub weekly: Vec<InsightsWeek>,
    /// Each day of the period, oldest first; empty for the 24-hour period.
    pub daily: Vec<InsightsBucket>,
    /// Each hour of the 24-hour period, oldest first; empty otherwise.
    pub hourly: Vec<InsightsBucket>,
    /// The wire's `breakdowns.model`.
    pub by_model: Vec<InsightsBreakdownRow>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub projects: Vec<ProjectTaskInsights>,
}

/// Conn Server insights returned by Omega for one Project.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProjectTaskInsights {
    pub project_id: i64,
    pub throughput: TaskThroughput,
    pub cycle_time_seconds: TaskCycleTime,
    /// Absent on older Orbits, as is `blocked_by_wait_seconds`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unblocked_queue_wait_seconds: Option<TaskCycleTime>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_by_wait_seconds: Option<TaskCycleTime>,
    pub review_rounds: u64,
    pub failure_causes: std::collections::BTreeMap<String, u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskThroughput {
    pub completed: u64,
    pub failed: u64,
    pub merged: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct TaskCycleTime {
    pub samples: usize,
    pub p50: Option<f64>,
    pub p90: Option<f64>,
    pub p95: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskInsightsQuery {
    pub period: InsightsPeriod,
    /// Orbit Project id. Without it the numbers cover every task this Node may read.
    pub project: Option<i64>,
}

// ---------------------------------------------------------------------------------------------
// Environments (`GET /conn/environments`)
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EnvironmentStatus {
    Registered,
    SessionExpired,
}

/// A registered Conn server, as Orbit lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrbitEnvironment {
    pub environment_id: String,
    pub label: String,
    pub url: String,
    pub server_version: Option<String>,
    pub registered_by: Option<String>,
    /// When the server last registered. A refused pairing waits for the next registration.
    pub registered_at: Option<String>,
    pub status: EnvironmentStatus,
    /// The container Instance whose server this is, or `None` for a self-registered server.
    pub instance_id: Option<i64>,
    /// `Stopped` means the Instance is asleep.
    pub power_state: Option<PowerState>,
    pub project_id: Option<i64>,
    pub project_name: Option<String>,
    pub project_slug: Option<String>,
    pub instance_name: Option<String>,
    pub node_name: Option<String>,
    pub instance_url: Option<String>,
}

impl From<super::fleet::OrbitServerTarget> for OrbitEnvironment {
    fn from(target: super::fleet::OrbitServerTarget) -> Self {
        use super::fleet::{OrbitTargetKind, OrbitTargetStatus};
        let instance_id = target.instance_id();
        let power_state = target.power_state();
        let node_name = target.node_name().map(str::to_owned);
        let mut env = Self {
            environment_id: target.server_id,
            label: target.label,
            url: target.url,
            server_version: target.server_version,
            registered_by: target.registered_by,
            registered_at: None,
            status: match target.status {
                OrbitTargetStatus::Registered => EnvironmentStatus::Registered,
                OrbitTargetStatus::SessionExpired => EnvironmentStatus::SessionExpired,
            },
            instance_id,
            power_state,
            node_name,
            project_id: None,
            project_name: None,
            project_slug: None,
            instance_name: None,
            instance_url: None,
        };
        if let OrbitTargetKind::Instance {
            instance_name,
            project_id,
            project_name,
            project_slug,
            instance_url,
            ..
        } = target.kind
        {
            env.instance_name = Some(instance_name);
            env.project_id = project_id;
            env.project_name = project_name;
            env.project_slug = project_slug;
            env.instance_url = instance_url;
        }
        env
    }
}

// ---------------------------------------------------------------------------------------------
// Decoding
// ---------------------------------------------------------------------------------------------

/// Decodes rows one by one: a row off the contract is left out, not the whole answer.
fn each_row<T: DeserializeOwned>(rows: &[Value]) -> Vec<T> {
    rows.iter()
        .filter_map(|row| serde_json::from_value(row.clone()).ok())
        .collect()
}

/// An optional array field: absent or null is empty; any other non-array fails the envelope.
fn optional_rows(value: Option<&Value>) -> Option<&[Value]> {
    match value {
        None | Some(Value::Null) => Some(&[]),
        Some(Value::Array(rows)) => Some(rows),
        Some(_) => None,
    }
}

/// The `{ data, meta: { next_cursor } }` list envelope.
pub fn decode_tasks_page(json: &Value) -> Option<TasksPage> {
    let rows = json.get("data")?.as_array()?;
    let next_cursor = match json.get("meta") {
        None => None,
        Some(meta) => match meta.as_object()?.get("next_cursor") {
            None | Some(Value::Null) => None,
            Some(Value::String(cursor)) => Some(cursor.clone()),
            Some(_) => return None,
        },
    };
    let tasks: Vec<TaskSummary> = rows
        .iter()
        .filter_map(|row| {
            let normalised = normalise_omega_task(row);
            serde_json::from_value::<TaskSummary>(normalised.clone())
                .ok()
                .map(|summary| finalize_summary(summary, &normalised))
        })
        .collect();
    Some(TasksPage {
        lane_counts: serde_json::from_value(json["meta"]["lane_counts"].clone()).ok(),
        skipped: rows.len() - tasks.len(),
        tasks,
        next_cursor,
    })
}

/// `{ data: <task> }` for one task, with objectives and subtasks in position order.
pub fn decode_task_detail(json: &Value) -> Option<TaskDetail> {
    try_decode_task_detail(json).ok()
}

/// Like [`decode_task_detail`], and the error names the failing field by path, such as
/// `data.execution.implementer_mode: unknown variant ...`.
pub fn try_decode_task_detail(json: &Value) -> Result<TaskDetail, String> {
    let data = json
        .get("data")
        .ok_or_else(|| "data: missing field".to_owned())?;
    let mut detail = decode_detail(data).map_err(|error| format!("data.{error}"))?;
    detail.subtasks.sort_by_key(|subtask| subtask.position);
    Ok(detail)
}

/// A task-create result, `{ data: <task> }`: its list-row fields, whatever else it carries.
pub fn decode_task_created(json: &Value) -> Option<TaskSummary> {
    let normalised = normalise_omega_task(json.get("data")?);
    serde_json::from_value::<TaskSummary>(normalised.clone())
        .ok()
        .map(|summary| finalize_summary(summary, &normalised))
}

/// The Hub's error envelope, loosely: only the code and message matter.
pub fn decode_error_envelope(json: &Value) -> Option<(String, String)> {
    let error = json.get("error")?;
    Some((
        error.get("code")?.as_str()?.to_owned(),
        error.get("message")?.as_str()?.to_owned(),
    ))
}

fn decode_bucket(row: &Value, key: &str) -> Option<InsightsBucket> {
    let date = row.get(key)?.as_str()?.to_owned();
    let values = InsightsSummary::deserialize(row).ok()?;
    // Orbit Omega may report only `completed`; a bucket needs one of the two counts.
    let merged = match row.get("merged").and_then(Value::as_f64) {
        Some(merged) => merged,
        None => {
            values.completed?;
            0.0
        }
    };
    Some(InsightsBucket {
        date,
        merged,
        values,
    })
}

/// `GET /api/v1/task-insights`. Every number decodes on its own.
pub(crate) fn decode_omega_insights(json: &Value, period: InsightsPeriod) -> Option<TaskInsights> {
    let projects: Vec<ProjectTaskInsights> =
        serde_json::from_value(json.get("data")?.clone()).ok()?;
    let sum =
        |read: fn(&ProjectTaskInsights) -> u64| projects.iter().map(|row| read(row) as f64).sum();
    Some(TaskInsights {
        period,
        current: InsightsSummary {
            tasks: Some(sum(|row| {
                row.throughput
                    .completed
                    .saturating_add(row.throughput.failed)
            })),
            completed: Some(sum(|row| row.throughput.completed)),
            merged: Some(sum(|row| row.throughput.merged)),
            review_rounds: Some(sum(|row| row.review_rounds)),
            ..InsightsSummary::default()
        },
        previous: InsightsSummary::default(),
        weekly: Vec::new(),
        daily: Vec::new(),
        hourly: Vec::new(),
        by_model: Vec::new(),
        projects,
    })
}

pub fn decode_task_insights(json: &Value) -> Option<TaskInsights> {
    let data = json.get("data")?.as_object()?;
    let period: InsightsPeriod = serde_json::from_value(data.get("period")?.clone()).ok()?;
    let summary = |key: &str| -> Option<InsightsSummary> {
        let value = data.get(key)?;
        value
            .is_object()
            .then(|| InsightsSummary::deserialize(value).ok())?
    };
    let current = summary("current")?;
    let previous = summary("previous")?;
    let weekly = each_row(optional_rows(data.get("weekly"))?);
    let daily = optional_rows(data.get("daily"))?
        .iter()
        .filter_map(|row| decode_bucket(row, "date"))
        .collect();
    let hourly = optional_rows(data.get("hourly"))?
        .iter()
        .filter_map(|row| decode_bucket(row, "hour"))
        .collect();
    let by_model = match data.get("breakdowns") {
        None => Vec::new(),
        Some(breakdowns) => each_row(optional_rows(breakdowns.as_object()?.get("model"))?),
    };
    // Optional and new: anything but an array of rows is ignored, not a failed answer.
    let projects = optional_rows(data.get("projects")).map_or_else(Vec::new, each_row);
    Some(TaskInsights {
        period,
        current,
        previous,
        weekly,
        daily,
        hourly,
        by_model,
        projects,
    })
}

/// A string the way the Hub stores it: trimmed, and `None` when nothing is left.
fn optional_text(value: Option<&Value>) -> Option<String> {
    let trimmed = value?.as_str()?.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn decode_environment(value: &Value) -> Option<OrbitEnvironment> {
    let data = value.as_object()?;
    let text = |key: &str| data.get(key).and_then(Value::as_str).map(str::to_owned);
    let status = match data.get("status")?.as_str()? {
        "registered" => EnvironmentStatus::Registered,
        "session_expired" => EnvironmentStatus::SessionExpired,
        _ => return None,
    };
    let power_state = match data.get("power_state").and_then(Value::as_str) {
        Some("running") => Some(PowerState::Running),
        Some("stopped") => Some(PowerState::Stopped),
        _ => None,
    };
    Some(OrbitEnvironment {
        environment_id: text("environment_id")?,
        label: text("label")?,
        url: text("url")?,
        server_version: text("server_version"),
        registered_by: text("registered_by"),
        registered_at: text("registered_at"),
        status,
        instance_id: data.get("instance_id").and_then(Value::as_i64),
        power_state,
        project_id: data.get("project_id").and_then(Value::as_i64),
        project_name: optional_text(data.get("project_name")),
        project_slug: optional_text(data.get("project_slug")),
        instance_name: optional_text(data.get("instance_name")),
        node_name: optional_text(data.get("node_name")),
        instance_url: optional_text(data.get("instance_url")),
    })
}

/// `{ data: [environment] }`; one bad entry fails the whole list, as in Conn.
pub fn decode_environments(json: &Value) -> Option<Vec<OrbitEnvironment>> {
    json.get("data")?
        .as_array()?
        .iter()
        .map(decode_environment)
        .collect()
}

// ---------------------------------------------------------------------------------------------
// Lanes, labels and workspace state
// ---------------------------------------------------------------------------------------------

/// Board lanes are a view over Orbit's statuses, not a lifecycle of their own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TaskLane {
    Backlog,
    Todo,
    InProgress,
    Done,
}

impl TaskLane {
    /// Every lane in board order.
    pub const ALL: [Self; 4] = [Self::Backlog, Self::Todo, Self::InProgress, Self::Done];

    pub fn label(self) -> &'static str {
        match self {
            Self::Backlog => "Backlog",
            Self::Todo => "To do",
            Self::InProgress => "In progress",
            Self::Done => "Done",
        }
    }

    pub fn of(status: TaskStatus) -> Self {
        match status {
            TaskStatus::Backlog => Self::Backlog,
            TaskStatus::Todo | TaskStatus::Reserved => Self::Todo,
            TaskStatus::Running
            | TaskStatus::Reviewing
            | TaskStatus::Settling
            | TaskStatus::WaitingForReview => Self::InProgress,
            TaskStatus::Completed | TaskStatus::Failed | TaskStatus::Cancelled => Self::Done,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TaskLabelTone {
    Info,
    Warning,
    Destructive,
    Muted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskLabel {
    pub label: &'static str,
    pub tone: TaskLabelTone,
}

/// The finer state a card names inside its lane, or `None` when the lane says enough.
pub fn task_label(status: TaskStatus, attention: Option<&TaskAttention>) -> Option<TaskLabel> {
    let label = |label, tone| Some(TaskLabel { label, tone });
    if attention.is_some_and(|a| a.kind == AttentionKind::Question) {
        return label("Needs answer", TaskLabelTone::Warning);
    }
    match status {
        TaskStatus::Failed => return label("Failed", TaskLabelTone::Destructive),
        TaskStatus::Cancelled => return label("Cancelled", TaskLabelTone::Muted),
        _ => {}
    }
    if attention.is_some_and(|a| a.kind != AttentionKind::Observation) {
        return label("Blocked", TaskLabelTone::Destructive);
    }
    match status {
        TaskStatus::Reviewing | TaskStatus::WaitingForReview => {
            label("In review", TaskLabelTone::Info)
        }
        TaskStatus::Running | TaskStatus::Settling => label("Working", TaskLabelTone::Info),
        _ => None,
    }
}

/// Where the task's workspace stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskEnvironment {
    NotStarted,
    Disposed,
    Stopped,
    Unreachable,
    Ready { environment_id: String },
}

impl TaskSummary {
    pub fn lane(&self) -> TaskLane {
        TaskLane::of(self.status)
    }

    pub fn label(&self) -> Option<TaskLabel> {
        if self.attention.is_some() {
            return task_label(self.status, self.attention.as_ref());
        }
        if self.needs_attention
            && !matches!(
                self.status,
                TaskStatus::Failed | TaskStatus::Cancelled | TaskStatus::Completed
            )
        {
            return Some(TaskLabel {
                label: "Blocked",
                tone: TaskLabelTone::Destructive,
            });
        }
        task_label(self.status, None)
    }

    pub fn environment(&self) -> TaskEnvironment {
        let trimmed_env_id = |workspace: &TaskWorkspace| -> Option<String> {
            workspace
                .conn_environment_id
                .as_deref()
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_owned)
        };
        let is_disposed_status =
            |status: &str| matches!(status, "removing" | "removed" | "destroying");

        if let Some(hub) = &self.hub {
            if self.workspace.is_none()
                && self.instance_id.is_none()
                && matches!(self.lane(), TaskLane::Backlog | TaskLane::Todo)
            {
                return TaskEnvironment::NotStarted;
            }
            if self
                .workspace
                .as_ref()
                .is_some_and(|workspace| is_disposed_status(&workspace.status))
            {
                return TaskEnvironment::Disposed;
            }
            if hub.power == TaskPower::Asleep {
                return TaskEnvironment::Stopped;
            }
            if self.workspace.is_none()
                && self.instance_id.is_none()
                && self.lane() == TaskLane::Done
            {
                return TaskEnvironment::Disposed;
            }
            if hub.is_conn_server_ready()
                && let Some(workspace) = &self.workspace
                && workspace.status == "active"
                && let Some(environment_id) = trimmed_env_id(workspace)
            {
                return TaskEnvironment::Ready { environment_id };
            }
            return TaskEnvironment::Unreachable;
        }

        // Legacy / pre-2E responses without an authoritative `hub` block.
        let Some(workspace) = &self.workspace else {
            return match self.lane() {
                TaskLane::Backlog | TaskLane::Todo if self.instance_id.is_none() => {
                    TaskEnvironment::NotStarted
                }
                TaskLane::Done if self.instance_id.is_none() => TaskEnvironment::Disposed,
                _ => TaskEnvironment::Unreachable,
            };
        };
        if is_disposed_status(&workspace.status) {
            return TaskEnvironment::Disposed;
        }
        if workspace.power_state == Some(PowerState::Stopped) {
            return TaskEnvironment::Stopped;
        }
        if workspace.status != "active" || workspace.power_state != Some(PowerState::Running) {
            return TaskEnvironment::Unreachable;
        }
        match trimmed_env_id(workspace) {
            None => TaskEnvironment::Unreachable,
            Some(environment_id) => TaskEnvironment::Ready { environment_id },
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    fn live() -> Value {
        serde_json::from_str(include_str!("../testdata/task_show_6296.json")).expect("task:show")
    }

    // Only the older, saved task shape contains inline agents and workspace metadata.
    fn saved_task() -> Value {
        let mut task = live();
        task["data"]["agents"] = json!([{
            "id": 3171, "role": "implementer",
            "conn": {"environment_id": "env-00000000", "thread_id": "thread-00000000"}
        }]);
        task["data"]["workspace"] = json!({
            "instance_id": 4044, "name": "task-6296", "status": "active",
            "node": {"id": 9, "name": "demo"}, "power_state": "running"
        });
        task
    }

    fn data_mut(json: &mut Value) -> &mut Value {
        &mut json["data"]
    }

    fn insights_wire(projects: Value, daily: Value) -> Value {
        json!({ "data": {
            "period": "7d",
            "current": { "tasks": 2, "completed": 2, "merged": 0 },
            "previous": {},
            "daily": daily,
            "projects": projects
        } })
    }

    #[test]
    fn keeps_buckets_with_completed_but_no_merged() {
        let daily = json!([
            { "date": "2026-11-17", "completed": 2 },
            { "date": "2026-11-18", "completed": 1, "merged": null },
            { "date": "2026-11-19", "merged": 3 },
            { "date": "2026-11-20", "tasks": 4 }
        ]);
        let insights = decode_task_insights(&insights_wire(json!([]), daily)).expect("decodes");
        let read: Vec<_> = insights
            .daily
            .iter()
            .map(|b| (b.date.as_str(), b.merged, b.values.completed))
            .collect();
        assert_eq!(
            read,
            vec![
                ("2026-11-17", 0.0, Some(2.0)),
                ("2026-11-18", 0.0, Some(1.0)),
                ("2026-11-19", 3.0, None),
            ]
        );
    }

    #[test]
    fn ignores_projects_that_are_not_an_array_and_drops_malformed_rows() {
        for projects in [json!(7), json!("seven"), json!({ "project_id": 7 })] {
            let insights =
                decode_task_insights(&insights_wire(projects, json!([]))).expect("decodes");
            assert!(insights.projects.is_empty());
        }
        let projects = json!([
            { "project_id": 7, "throughput": {} },
            {
                "project_id": 8,
                "throughput": { "completed": 2, "failed": 0, "merged": 0 },
                "cycle_time_seconds": { "samples": 0, "p50": null, "p90": null, "p95": null },
                "review_rounds": 0,
                "failure_causes": {}
            }
        ]);
        let insights = decode_task_insights(&insights_wire(projects, json!([]))).expect("decodes");
        let ids: Vec<_> = insights.projects.iter().map(|p| p.project_id).collect();
        assert_eq!(ids, vec![8]);
    }

    #[test]
    fn decodes_both_queue_waits_and_older_answers_without_them() {
        let time = |p50: f64| json!({ "samples": 1, "p50": p50, "p90": p50, "p95": p50 });
        let older = json!({
            "project_id": 7,
            "throughput": { "completed": 0, "failed": 0, "merged": 0 },
            "cycle_time_seconds": time(3.0),
            "review_rounds": 0,
            "failure_causes": {}
        });
        let mut newer = older.clone();
        newer["project_id"] = json!(8);
        newer["unblocked_queue_wait_seconds"] = time(40.0);
        newer["blocked_by_wait_seconds"] = time(0.0);
        let daily = json!([
            { "date": "2026-11-18", "merged": 1 },
            { "date": "2026-11-19", "merged": 1, "unblocked_queue_wait_ms": 40_000, "blocked_by_wait_ms": 0 }
        ]);
        let insights =
            decode_task_insights(&insights_wire(json!([older, newer]), daily)).expect("decodes");
        let waits: Vec<_> = insights
            .daily
            .iter()
            .map(|b| {
                (
                    b.values.unblocked_queue_wait_ms,
                    b.values.blocked_by_wait_ms,
                )
            })
            .collect();
        assert_eq!(waits, [(None, None), (Some(40_000.0), Some(0.0))]);
        let [older, newer] = insights.projects.as_slice() else {
            panic!("both Projects decode: {:?}", insights.projects);
        };
        assert_eq!(older.unblocked_queue_wait_seconds, None);
        assert_eq!(older.blocked_by_wait_seconds, None);
        let p50 = |time: Option<TaskCycleTime>| time.and_then(|time| time.p50);
        assert_eq!(p50(newer.unblocked_queue_wait_seconds), Some(40.0));
        assert_eq!(p50(newer.blocked_by_wait_seconds), Some(0.0));
    }

    #[test]
    fn decodes_the_saved_task_detail() {
        let task = try_decode_task_detail(&saved_task()).expect("detail");
        assert_eq!(task.summary.id, 6296);
        assert_eq!(task.summary.status, TaskStatus::Running);
        assert_eq!(task.implementer_mode(), ImplementerMode::Task);
        assert!(task.subtasks.is_empty());
        assert_eq!(task.agents.len(), 1);
        assert_eq!(task.agents[0].role, AgentRole::Implementer);
        assert_eq!(task.agents[0].state, None);
        assert!(task.agents[0].conn.is_some());
        assert_eq!(task.metrics.tokens, None);
        let workspace = task.summary.workspace.as_ref().expect("workspace");
        assert_eq!(workspace.power_state, Some(PowerState::Running));
        assert_eq!(task.summary.pull_request, None);
    }

    #[test]
    fn task_objectives_are_ordered_and_allow_new_fields_and_legacy_tasks() {
        let mut json = live();
        json["data"]["objectives"][0]["future_field"] = json!({"value": true});
        let detail = try_decode_task_detail(&json).expect("objectives");
        let [first, second] = detail.objectives.as_slice() else {
            panic!("expected both objectives");
        };
        assert_eq!((first.position, first.id.as_str()), (1, "fix"));
        assert!(first.checked);
        assert!(!first.requires_hosted_ci);
        assert_eq!(first.area.as_deref(), Some("Browser"));
        assert_eq!(first.verify_note.as_deref(), Some("Check both fixtures."));
        assert_eq!((second.position, second.id.as_str()), (2, "browser-check"));
        assert!(!second.checked);
        assert!(second.requires_hosted_ci);
        assert_eq!(second.verify_note, None);

        let data = json["data"].as_object_mut().expect("task");
        data.remove("objectives");
        data.insert(
            "subtasks".into(),
            json!([{"id": 8, "position": 1, "title": "Earlier", "status": "completed"}]),
        );
        data.insert(
            "deliverables".into(),
            json!([{"id": "old", "type": "review", "description": "Earlier check"}]),
        );
        let legacy = try_decode_task_detail(&json).expect("legacy task");
        assert!(legacy.objectives.is_empty());
        assert_eq!(legacy.subtasks.len(), 1);
        assert_eq!(legacy.deliverables.len(), 1);
    }

    fn with_preview(preview: Value) -> TaskDetail {
        let mut json = saved_task();
        data_mut(&mut json)["interactive"] = json!({ "preview": preview });
        try_decode_task_detail(&json).expect("detail")
    }

    fn hub_preview() -> TaskPreview {
        TaskPreview {
            url: "https://task-629.orbit.test".to_owned(),
            node: "nick".to_owned(),
        }
    }

    fn here(environment: &str) -> bool {
        environment == "env-00000000"
    }

    fn preview_request() -> PreviewRequest {
        PreviewRequest {
            task_id: 6296,
            thread_id: "thread-00000000".to_owned(),
            thread_made_task: false,
            shown: Some(hub_preview()),
        }
    }

    #[test]
    fn decodes_the_interactive_preview_and_keeps_it_through_a_round_trip() {
        let task = with_preview(json!({ "url": "https://task-629.orbit.test", "node": "nick" }));
        // Hub's `https://{domain}` reads with or without the root slash the URL parser adds.
        assert_eq!(task.interactive.preview, Some(hub_preview()));
        let saved = serde_json::to_value(&task).expect("serialize");
        assert_eq!(
            saved["interactive"]["preview"],
            json!({ "url": "https://task-629.orbit.test", "node": "nick" })
        );
        let reread: TaskDetail = serde_json::from_value(saved).expect("reread");
        assert_eq!(reread, task);
    }

    #[test]
    fn a_task_without_interactive_facts_decodes_as_before() {
        let task = try_decode_task_detail(&live()).expect("detail");
        assert_eq!(task.interactive, TaskInteractive::default());
        let saved = serde_json::to_value(&task).expect("serialize");
        assert!(saved.get("interactive").is_none(), "nothing new is written");
        for interactive in [json!(null), json!({}), json!(7), json!({ "preview": null })] {
            let mut json = live();
            data_mut(&mut json)["interactive"] = interactive.clone();
            let task = try_decode_task_detail(&json).expect("detail");
            assert_eq!(task.interactive.preview, None, "{interactive}");
        }
    }

    #[test]
    fn decodes_the_interactive_phase_and_keeps_unknown_phases() {
        for (raw, phase) in [
            ("pending", TaskInteractivePhase::Pending),
            ("idle", TaskInteractivePhase::Active),
            ("working", TaskInteractivePhase::Active),
            ("awaiting_approval", TaskInteractivePhase::Active),
            ("waiting_for_input", TaskInteractivePhase::Active),
            ("finishing", TaskInteractivePhase::Finishing),
            ("ended", TaskInteractivePhase::Ended),
            ("paused", TaskInteractivePhase::Unknown("paused".into())),
        ] {
            let mut json = live();
            data_mut(&mut json)["interactive"] = json!({ "phase": raw, "preview": null });
            let task = try_decode_task_detail(&json).expect("detail");
            assert_eq!(task.interactive.phase.as_ref(), Some(&phase), "{raw}");
            assert_eq!(
                phase.is_finishing_or_ended(),
                matches!(raw, "finishing" | "ended")
            );
            let saved = serde_json::to_value(&task).expect("serialize");
            let reread: TaskDetail = serde_json::from_value(saved).expect("reread");
            assert_eq!(reread.interactive.phase, Some(phase));
        }
        for phase in [json!(7), json!(null), json!({ "x": 1 })] {
            let mut json = live();
            data_mut(&mut json)["interactive"] = json!({ "phase": phase });
            let task = try_decode_task_detail(&json).expect("detail");
            assert_eq!(task.interactive.phase, None, "{phase}");
        }
    }

    #[test]
    fn a_preview_off_hubs_shape_reads_as_absent() {
        for preview in [
            json!({ "url": "http://task-629.orbit.test", "node": "nick" }),
            json!({ "url": "https://task-629.orbit.test/admin", "node": "nick" }),
            json!({ "url": "https://task-629.orbit.test/?next=evil", "node": "nick" }),
            json!({ "url": "https://task-629.orbit.test/#x", "node": "nick" }),
            json!({ "url": "https://user:pw@task-629.orbit.test", "node": "nick" }),
            json!({ "url": "https://task-629.orbit.test:8443", "node": "nick" }),
            json!({ "url": "https://127.0.0.1", "node": "nick" }),
            json!({ "url": "https://localhost", "node": "nick" }),
            json!({ "url": "javascript:alert(1)", "node": "nick" }),
            json!({ "url": "file:///etc/passwd", "node": "nick" }),
            json!({ "url": "https://task-629.orbit.test", "node": " " }),
            json!({ "url": "https://task-629.orbit.test" }),
            json!({ "url": 7, "node": "nick" }),
            json!("https://task-629.orbit.test"),
        ] {
            let task = with_preview(preview.clone());
            assert_eq!(task.interactive.preview, None, "{preview}");
            assert_eq!(task.summary.id, 6296, "the rest of the task still reads");
        }
    }

    #[test]
    fn authorizes_only_the_fresh_preview_of_this_threads_task() {
        let fresh = with_preview(json!({ "url": "https://task-629.orbit.test", "node": "nick" }));
        assert_eq!(
            authorize_preview(&preview_request(), &fresh, here),
            Ok(hub_preview())
        );
        // A request without an earlier read still opens the fresh preview.
        let unseen = PreviewRequest {
            shown: None,
            ..preview_request()
        };
        assert_eq!(authorize_preview(&unseen, &fresh, here), Ok(hub_preview()));
        // The thread that made the task holds its receipt.
        let maker = PreviewRequest {
            thread_id: "thread-maker".to_owned(),
            thread_made_task: true,
            ..preview_request()
        };
        assert_eq!(authorize_preview(&maker, &fresh, here), Ok(hub_preview()));
    }

    #[test]
    fn refuses_a_changed_missing_or_foreign_preview() {
        let fresh = with_preview(json!({ "url": "https://task-629.orbit.test", "node": "nick" }));
        let moved = with_preview(json!({ "url": "https://task-630.orbit.test", "node": "nick" }));
        assert_eq!(
            authorize_preview(&preview_request(), &moved, here),
            Err(PreviewRefusal::Changed),
            "a cached address is never opened when Hub now names another"
        );
        let other_node =
            with_preview(json!({ "url": "https://task-629.orbit.test", "node": "beast" }));
        assert_eq!(
            authorize_preview(&preview_request(), &other_node, here),
            Err(PreviewRefusal::Changed)
        );
        let gone = try_decode_task_detail(&saved_task()).expect("detail");
        assert_eq!(
            authorize_preview(&preview_request(), &gone, here),
            Err(PreviewRefusal::Withdrawn),
            "no preview in the fresh read: access was denied or the route is down"
        );
        let other_task = PreviewRequest {
            task_id: 6297,
            ..preview_request()
        };
        assert_eq!(
            authorize_preview(&other_task, &fresh, here),
            Err(PreviewRefusal::WrongTask)
        );
        let other_thread = PreviewRequest {
            thread_id: "thread-other".to_owned(),
            ..preview_request()
        };
        assert_eq!(
            authorize_preview(&other_thread, &fresh, here),
            Err(PreviewRefusal::NotThisThread)
        );
        assert_eq!(
            authorize_preview(&preview_request(), &fresh, |env| env == "env-other"),
            Err(PreviewRefusal::NotThisThread)
        );
    }

    #[test]
    fn agent_states_decode_from_the_wire() {
        for (wire, state) in [
            ("idle", AgentState::Idle),
            ("working", AgentState::Working),
            ("asking_for_input", AgentState::AskingForInput),
            ("awaiting_approval", AgentState::AwaitingApproval),
            ("done", AgentState::Done),
            ("failed", AgentState::Failed),
            ("stopped", AgentState::Stopped),
            ("dreaming", AgentState::Unknown),
        ] {
            let mut json = saved_task();
            data_mut(&mut json)["agents"][0]["state"] = json!(wire);
            let task = try_decode_task_detail(&json).expect("detail");
            assert_eq!(task.agents[0].state, Some(state), "{wire}");
        }
        assert!(AgentState::AwaitingApproval.needs_attention());
        assert!(AgentState::AskingForInput.needs_attention());
        assert!(!AgentState::Failed.needs_attention());
    }

    #[test]
    fn unknown_literals_degrade_instead_of_failing_the_read() {
        let mut json = saved_task();
        let data = data_mut(&mut json);
        data["execution"]["implementer_mode"] = json!("swarm");
        data["workspace"]["power_state"] = json!("hibernating");
        data["pull_request"] =
            json!({ "number": 9, "url": "https://example.test/pull/9", "state": "draft" });
        data["attention"] = json!({ "kind": "escalation", "question": null, "reason": "odd" });
        data["agents"][0]["role"] = json!("auditor");
        data["agents"][0]["state"] = json!("dreaming");
        data["work_status"] = json!("some_future_status");
        data["review"] = json!("auto_v2");
        let task = try_decode_task_detail(&json).expect("detail");
        assert_eq!(task.implementer_mode(), ImplementerMode::Task);
        let workspace = task.summary.workspace.as_ref().expect("workspace");
        assert_eq!(workspace.power_state, None);
        let pull_request = task.summary.pull_request.as_ref().expect("pull request");
        assert_eq!(pull_request.number, 9);
        assert_eq!(pull_request.state, None);
        // An attention kind this version does not name reads as no attention.
        assert_eq!(task.summary.attention, None);
        assert_eq!(task.agents[0].role, AgentRole::Unknown);
        assert_eq!(task.agents[0].state, Some(AgentState::Unknown));
    }

    #[test]
    fn null_and_missing_fields_read_as_neutral_values() {
        let mut json = live();
        let data = data_mut(&mut json);
        for key in [
            "execution",
            "metrics",
            "subtasks",
            "agents",
            "subtask_counts",
            "brief",
            "workspace",
            "pull_request",
            "attention",
            "last_activity_at",
            "created_at",
        ] {
            data[key] = Value::Null;
        }
        let task = try_decode_task_detail(&json).expect("detail with nulls");
        assert_eq!(task.implementer_mode(), ImplementerMode::Task);
        assert_eq!(task.metrics, TaskMetrics::default());
        assert!(task.subtasks.is_empty());
        assert!(task.agents.is_empty());
        assert_eq!(task.summary.subtask_counts, SubtaskCounts::default());
        assert_eq!(task.brief, "");
        assert_eq!(task.summary.workspace, None);
        let data = data_mut(&mut json).as_object_mut().expect("object");
        for key in [
            "execution",
            "metrics",
            "subtasks",
            "agents",
            "subtask_counts",
            "brief",
        ] {
            data.remove(key);
        }
        let task = try_decode_task_detail(&json).expect("detail with missing fields");
        assert!(task.agents.is_empty());
        assert_eq!(task.implementer_mode(), ImplementerMode::Task);
    }

    #[test]
    fn wrong_typed_numbers_and_nulls_inside_agents_and_metrics_are_tolerated() {
        let mut json = saved_task();
        let data = data_mut(&mut json);
        data["metrics"] = json!({ "duration_ms": "soon", "tokens": null, "lines_added": 3 });
        data["agents"][0]["subtask_ids"] = Value::Null;
        data["agents"][0]["attempt"] = Value::Null;
        data["agents"][0]["needs_input"] = Value::Null;
        data["agents"][0]["conn"] = Value::Null;
        // An agent row without a role is off the contract: left out, not the page.
        data["agents"]
            .as_array_mut()
            .expect("agents")
            .push(json!({ "id": 99 }));
        let task = try_decode_task_detail(&json).expect("detail");
        assert_eq!(task.metrics.duration_ms, None);
        assert_eq!(task.metrics.lines_added, Some(3.0));
        assert_eq!(task.agents.len(), 1);
        assert_eq!(task.agents[0].attempt, 1);
        assert!(task.agents[0].subtask_ids.is_empty());
        assert_eq!(task.agents[0].conn, None);
    }

    #[test]
    fn a_broken_response_names_the_failing_field() {
        let mut json = live();
        data_mut(&mut json)["project"] = json!({ "slug": "x", "name": "x" });
        let error = try_decode_task_detail(&json).expect_err("project id is required");
        assert!(error.starts_with("data.project:"), "{error}");
        assert!(error.contains("missing field `id`"), "{error}");

        let mut json = live();
        data_mut(&mut json)["status"] = json!("teleporting");
        let error = try_decode_task_detail(&json).expect_err("status is required");
        assert!(error.contains("unknown variant `teleporting`"), "{error}");

        let mut json = live();
        data_mut(&mut json)["subtasks"] = json!([{ "id": 1, "position": 1, "title": 7 }]);
        let error = try_decode_task_detail(&json).expect_err("subtask title is a string");
        assert!(error.contains("subtasks[0].title"), "{error}");

        let error = try_decode_task_detail(&json!({ "nope": 1 })).expect_err("no data");
        assert!(error.contains("data"), "{error}");
        assert_eq!(decode_task_detail(&json!({ "nope": 1 })), None);
    }

    #[test]
    fn a_list_row_keeps_the_strict_contract_while_the_detail_degrades() {
        let mut json = live();
        let row = data_mut(&mut json).clone();
        let mut odd_state = row.clone();
        odd_state["pull_request"] = json!({ "number": 1, "url": "u", "state": "draft" });
        let mut odd_status = row.clone();
        odd_status["status"] = json!("teleporting");
        let mut nulls = row.clone();
        nulls["subtask_counts"] = Value::Null;
        nulls["created_at"] = Value::Null;
        let page = decode_tasks_page(
            &json!({ "data": [row, odd_state.clone(), odd_status, nulls], "meta": {} }),
        )
        .expect("page");
        assert_eq!(
            page.tasks.iter().map(|t| t.id).collect::<Vec<_>>(),
            vec![6296, 6296]
        );
        assert_eq!(page.skipped, 2);
        let detail = try_decode_task_detail(&json!({ "data": odd_state })).expect("detail");
        assert_eq!(detail.summary.pull_request.map(|p| p.number), Some(1));
    }

    #[test]
    fn summary_times_and_lane_counts_are_optional() {
        let mut row = hub_task_row();
        row["started_at"] = json!("2026-11-23T12:00:00Z");
        let mut page = json!({"data":[row], "meta":{"lane_counts":{"backlog":1,"todo":2,"in_progress":3,"done":4}}});
        let decoded = decode_tasks_page(&page).expect("page");
        assert_eq!(
            decoded.tasks[0].started_at.as_deref(),
            Some("2026-11-23T12:00:00Z")
        );
        assert_eq!(decoded.lane_counts.expect("totals").in_progress, 3);
        for invalid in [Value::Null, json!(7)] {
            page["data"][0]["started_at"] = invalid.clone();
            page["meta"]["lane_counts"] = invalid;
            let decoded = decode_tasks_page(&page).expect("page");
            assert_eq!(decoded.tasks[0].started_at, None);
            assert_eq!(decoded.lane_counts, None);
        }
    }

    fn hub_task_row() -> Value {
        json!({
            "id": 42,
            "parent_id": null,
            "project": { "id": 7, "slug": "shop", "name": "shop", "code": "SHO" },
            "instance_id": 81,
            "start_waiting": null,
            "title": "Example",
            "brief": "**Problem:**\n- Broken.\n\n**Expected outcome:**\n- Fixed.\n\n**Guardrails:**\n- Must hold: scope.",
            "status": "running",
            "needs_attention": false,
            "attention": null,
            "deliverables": [{ "id": "tests", "type": "command", "description": "Pass", "command": "cargo test" }],
            "subtasks": [],
            "todo_readiness": null,
            "created_at": "2026-12-07T10:00:00Z",
            "updated_at": "2026-12-07T10:00:00Z",
            "hub": {
                "power": "awake",
                "setup": "ready",
                "conn_server": "usable",
                "available_actions": ["start", "cancel"]
            }
        })
    }

    #[test]
    fn rows_with_the_board_card_fields_decode_with_every_value_and_with_null() {
        let mut card = hub_task_row();
        card["number"] = json!(12);
        card["todo_since"] = json!("2026-12-07T10:00:00Z");
        card["merged_at"] = json!("2026-12-08T10:00:00Z");
        card["tokens"] = json!(1_234_567);
        card["line_diff"] = json!({ "additions": 0, "deletions": 3 });
        card["objective_counts"] = json!({ "checked": 1, "total": 2 });
        let mut rows = Vec::new();
        for state in [json!("open"), json!("merged"), json!("closed"), Value::Null] {
            for checks in [
                json!("passing"),
                json!("pending"),
                json!("failing"),
                Value::Null,
            ] {
                card["pull_request"] = json!({ "number": 5, "url": "u", "commit": "c", "state": state, "checks": checks });
                rows.push(card.clone());
            }
        }
        for field in [
            "todo_since",
            "merged_at",
            "tokens",
            "line_diff",
            "objective_counts",
            "pull_request",
        ] {
            card[field] = Value::Null;
        }
        rows.push(card);
        let page = decode_tasks_page(&json!({ "data": rows, "meta": {} })).expect("page");
        assert_eq!(page.skipped, 0);
        for (row, summary) in rows.iter().zip(&page.tasks) {
            let detail = try_decode_task_detail(&json!({ "data": row })).expect("detail");
            assert_eq!(&detail.summary, summary);
        }
        let state = |index: usize| {
            page.tasks[index]
                .pull_request
                .as_ref()
                .and_then(|p| p.state)
        };
        assert_eq!(state(0), Some(PullRequestState::Open));
        assert_eq!(state(4), Some(PullRequestState::Merged));
        assert_eq!(state(8), Some(PullRequestState::Closed));
        assert_eq!(state(12), None);
        let lines = TaskLineDiff {
            additions: 0,
            deletions: 3,
        };
        assert_eq!(page.tasks[0].tokens, Some(1_234_567));
        assert_eq!(page.tasks[0].line_diff, Some(lines));
        let unknown = page.tasks.last().expect("the row of nulls");
        assert_eq!((unknown.tokens, unknown.line_diff), (None, None));
    }

    #[test]
    fn draft_and_merge_queue_flags_keep_unknown_apart_from_false() {
        let known = [
            (json!(true), Some(true)),
            (json!(false), Some(false)),
            (Value::Null, None),
            // A later Hub's other type is unknown and never costs the row.
            (json!("maybe"), None),
        ];
        let mut rows = Vec::new();
        let mut expected = Vec::new();
        for (draft, is_draft) in &known {
            for (queued, in_merge_queue) in &known {
                let mut row = hub_task_row();
                row["pull_request"] = json!({ "number": 5, "url": "u", "commit": "c", "state": "open",
                    "checks": null, "is_draft": draft, "in_merge_queue": queued });
                rows.push(row);
                expected.push((*is_draft, *in_merge_queue));
            }
        }
        // A Hub from before the fields.
        let mut row = hub_task_row();
        row["pull_request"] = json!({ "number": 5, "url": "u", "commit": "c", "state": "open" });
        rows.push(row);
        expected.push((None, None));
        let page = decode_tasks_page(&json!({ "data": rows, "meta": {} })).expect("page");
        assert_eq!(page.skipped, 0);
        assert_eq!(page.tasks.len(), expected.len());
        for ((row, summary), flags) in rows.iter().zip(&page.tasks).zip(expected) {
            let pull = summary.pull_request.as_ref().expect("pull request");
            assert_eq!((pull.is_draft, pull.in_merge_queue), flags);
            assert_eq!(pull.state, Some(PullRequestState::Open));
            let detail = try_decode_task_detail(&json!({ "data": row })).expect("detail");
            assert_eq!(&detail.summary, summary);
        }
    }

    #[test]
    fn decodes_hub_2e_facts_identically_across_list_and_detail() {
        let mut row = hub_task_row();
        row["status"] = json!("backlog");
        row["instance_id"] = Value::Null;
        row["todo_readiness"] = json!({ "ready": true, "issues": [] });
        row["hub"] = json!({
            "power": "unknown",
            "setup": "unknown",
            "conn_server": "unknown",
            "available_actions": ["move_to_todo", "cancel"]
        });

        let page = decode_tasks_page(&json!({ "data": [row.clone()], "meta": {} })).expect("page");
        let detail = try_decode_task_detail(&json!({ "data": row })).expect("detail");
        assert_eq!(page.skipped, 0);
        assert_eq!(page.tasks[0], detail.summary);
        assert_eq!(detail.summary.environment(), TaskEnvironment::NotStarted);
        assert_eq!(
            detail.summary.todo_readiness,
            Some(TaskTodoReadiness {
                ready: true,
                issues: Vec::new()
            })
        );
        assert_eq!(
            detail.summary.hub,
            Some(HubTaskState {
                power: TaskPower::Unknown,
                setup: TaskSetup::Unknown,
                conn_server: TaskConnServer::Unknown,
                available_actions: vec![TaskAction::MoveToTodo, TaskAction::Cancel],
                review_approval_id: None,
            })
        );

        let mut waiting = hub_task_row();
        waiting["status"] = json!("todo");
        waiting["instance_id"] = Value::Null;
        waiting["start_waiting"] = json!({
            "code": "instance.default_seed_in_flight",
            "message": "Refreshing.",
            "since": "2026-12-07T10:00:00Z",
            "position": 1
        });
        waiting["hub"] = json!({
            "power": "unknown",
            "setup": "unknown",
            "conn_server": "unknown",
            "available_actions": ["start", "cancel"]
        });
        let page =
            decode_tasks_page(&json!({ "data": [waiting.clone()], "meta": {} })).expect("page");
        let detail = try_decode_task_detail(&json!({ "data": waiting })).expect("detail");
        assert_eq!(page.tasks[0], detail.summary);
        assert_eq!(
            detail.summary.start_waiting,
            Some(TaskStartWaiting {
                code: "instance.default_seed_in_flight".to_owned(),
                message: "Refreshing.".to_owned(),
                since: Some("2026-12-07T10:00:00Z".to_owned()),
                position: Some(1),
            })
        );
    }

    #[test]
    fn preserves_unknowns_keeps_hub_actions_and_grants_nothing_from_absent_or_invalid_fields() {
        // Future Hub enum literals degrade to Unknown while preserving recognised recovery actions.
        let mut future_hub = hub_task_row();
        future_hub["hub"] = json!({
            "power": "warming",
            "setup": "pending",
            "conn_server": "degraded",
            "available_actions": ["start", "future_action", "cancel", "start"]
        });
        let decoded = try_decode_task_detail(&json!({ "data": future_hub }))
            .expect("future hub")
            .summary;
        assert_eq!(
            decoded.hub,
            Some(HubTaskState {
                power: TaskPower::Unknown,
                setup: TaskSetup::Unknown,
                conn_server: TaskConnServer::Unknown,
                available_actions: vec![TaskAction::Start, TaskAction::Cancel],
                review_approval_id: None,
            })
        );
        assert_eq!(decoded.environment(), TaskEnvironment::Unreachable);

        // Hub is authoritative: actions it offers survive even when the task's other facts look
        // contradictory, and the client never adds or removes one on its own.
        let mut hub_offers = hub_task_row();
        hub_offers["hub"]["available_actions"] =
            json!(["complete", "move_to_todo", "request_changes"]);
        hub_offers["hub"]["review_approval_id"] = json!("approval-1");
        let decoded = try_decode_task_detail(&json!({ "data": hub_offers }))
            .expect("hub offers")
            .summary;
        let hub = decoded.hub.expect("hub");
        assert_eq!(
            hub.available_actions,
            vec![
                TaskAction::Complete,
                TaskAction::MoveToTodo,
                TaskAction::RequestChanges
            ]
        );
        assert_eq!(hub.review_approval_id.as_deref(), Some("approval-1"));

        // A non-string approval ID reads as absent.
        let mut odd_approval = hub_task_row();
        odd_approval["hub"]["review_approval_id"] = json!(42);
        let decoded = try_decode_task_detail(&json!({ "data": odd_approval }))
            .expect("odd approval")
            .summary;
        assert_eq!(decoded.hub.expect("hub").review_approval_id, None);

        // Backlog move_to_todo stays when Hub offers it, whatever readiness the read carried;
        // absent available_actions never invents permissions even when ready is true.
        let mut backlog_blocked = hub_task_row();
        backlog_blocked["status"] = json!("backlog");
        backlog_blocked["instance_id"] = Value::Null;
        backlog_blocked["todo_readiness"] = json!({
            "ready": false,
            "issues": [{ "code": "tasks.brief_invalid", "message": "Missing section." }]
        });
        backlog_blocked["hub"]["available_actions"] = json!(["move_to_todo", "cancel"]);
        let decoded = try_decode_task_detail(&json!({ "data": backlog_blocked }))
            .expect("backlog blocked")
            .summary;
        assert_eq!(
            decoded.hub.expect("hub").available_actions,
            vec![TaskAction::MoveToTodo, TaskAction::Cancel]
        );

        let mut backlog_no_readiness = hub_task_row();
        backlog_no_readiness["status"] = json!("backlog");
        backlog_no_readiness["instance_id"] = Value::Null;
        backlog_no_readiness
            .as_object_mut()
            .unwrap()
            .remove("todo_readiness");
        backlog_no_readiness["hub"]["available_actions"] = json!(["move_to_todo", "cancel"]);
        let decoded = try_decode_task_detail(&json!({ "data": backlog_no_readiness }))
            .expect("backlog no readiness")
            .summary;
        assert_eq!(decoded.todo_readiness, None);
        assert_eq!(
            decoded.hub.expect("hub").available_actions,
            vec![TaskAction::MoveToTodo, TaskAction::Cancel]
        );

        let mut backlog_no_actions = hub_task_row();
        backlog_no_actions["status"] = json!("backlog");
        backlog_no_actions["instance_id"] = Value::Null;
        backlog_no_actions["todo_readiness"] = json!({ "ready": true, "issues": [] });
        backlog_no_actions["hub"]
            .as_object_mut()
            .unwrap()
            .remove("available_actions");
        let decoded = try_decode_task_detail(&json!({ "data": backlog_no_actions }))
            .expect("backlog no actions")
            .summary;
        assert!(decoded.hub.expect("hub").available_actions.is_empty());

        // Contradictory todo_readiness (ready: true with issues) clamps to ready: false.
        let mut contradictory = hub_task_row();
        contradictory["status"] = json!("backlog");
        contradictory["instance_id"] = Value::Null;
        contradictory["todo_readiness"] = json!({
            "ready": true,
            "issues": [{ "code": "tasks.brief_invalid", "message": "Still missing." }]
        });
        contradictory["hub"]["available_actions"] = json!(["move_to_todo", "cancel"]);
        let decoded = try_decode_task_detail(&json!({ "data": contradictory }))
            .expect("contradictory")
            .summary;
        assert!(!decoded.todo_readiness.as_ref().expect("readiness").ready);
        assert_eq!(
            decoded.hub.expect("hub").available_actions,
            vec![TaskAction::MoveToTodo, TaskAction::Cancel]
        );

        // Invalid non-object hub, todo_readiness, start_waiting, needs_attention grant nothing.
        let mut invalid = hub_task_row();
        invalid["hub"] = json!("usable");
        invalid["todo_readiness"] = json!("yes");
        invalid["start_waiting"] = json!(123);
        invalid["needs_attention"] = json!("yes");
        let decoded = try_decode_task_detail(&json!({ "data": invalid }))
            .expect("invalid optional fields")
            .summary;
        assert_eq!(decoded.hub, None);
        assert_eq!(decoded.todo_readiness, None);
        assert_eq!(decoded.start_waiting, None);
        assert!(!decoded.needs_attention);
    }

    #[test]
    fn preserves_independent_attention_and_legacy_unknown_power_without_inventing_ready() {
        let mut flag_only = hub_task_row();
        flag_only["needs_attention"] = json!(true);
        flag_only["attention"] = Value::Null;
        let decoded = try_decode_task_detail(&json!({ "data": flag_only }))
            .expect("flag only")
            .summary;
        assert!(decoded.needs_attention);
        assert_eq!(decoded.attention, None);
        assert_eq!(decoded.label().map(|l| l.label), Some("Blocked"));

        let mut start_failed = hub_task_row();
        start_failed["needs_attention"] = json!(true);
        start_failed["attention"] = json!({
            "reason": "start_failed",
            "message": null,
            "since": "2026-12-07T10:00:00Z"
        });
        let decoded = try_decode_task_detail(&json!({ "data": start_failed }))
            .expect("start failed")
            .summary;
        let att = decoded.attention.expect("attention");
        assert_eq!(att.kind, AttentionKind::Failure);
        assert_eq!(att.reason.as_deref(), Some("start_failed"));
        assert_eq!(att.message, None);
        assert_eq!(att.since.as_deref(), Some("2026-12-07T10:00:00Z"));

        // Legacy unknown power_state decodes identically on list and detail, and never yields Ready.
        let mut legacy = hub_task_row();
        legacy.as_object_mut().unwrap().remove("hub");
        legacy["workspace"] = json!({
            "instance_id": 81,
            "name": "work",
            "status": "active",
            "power_state": "hibernating",
            "conn_environment_id": "env-81"
        });
        let page =
            decode_tasks_page(&json!({ "data": [legacy.clone()], "meta": {} })).expect("page");
        let detail = try_decode_task_detail(&json!({ "data": legacy })).expect("detail");
        assert_eq!(page.skipped, 0);
        assert_eq!(page.tasks[0], detail.summary);
        assert_eq!(detail.summary.environment(), TaskEnvironment::Unreachable);

        // Missing legacy power or empty environment ID never yields Ready.
        let mut no_power = legacy.clone();
        no_power["workspace"]
            .as_object_mut()
            .unwrap()
            .remove("power_state");
        assert_eq!(
            try_decode_task_detail(&json!({ "data": no_power }))
                .expect("no power")
                .summary
                .environment(),
            TaskEnvironment::Unreachable
        );

        let mut empty_id = legacy;
        empty_id["workspace"]["power_state"] = json!("running");
        empty_id["workspace"]["conn_environment_id"] = json!("   ");
        assert_eq!(
            try_decode_task_detail(&json!({ "data": empty_id }))
                .expect("empty id")
                .summary
                .environment(),
            TaskEnvironment::Unreachable
        );

        // Minimal legacy active row with no workspace is Unreachable, not confirmed Disposed.
        let minimal = json!({
            "id": 42,
            "project": { "id": 7, "slug": "shop", "name": "shop", "code": "SHO" },
            "status": "running",
            "title": "Minimal"
        });
        let decoded = try_decode_task_detail(&json!({ "data": minimal }))
            .expect("minimal")
            .summary;
        assert_eq!(decoded.environment(), TaskEnvironment::Unreachable);
    }
}
