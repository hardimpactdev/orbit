//! Conn observations from a node and the inventory the node reconciles against.

use chrono::{DateTime, Utc};
use data_encoding::HEXLOWER;
pub use orbit_hub_operations::turn_failure::TurnFailureReason;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

/// The running Instance IDs served by the requesting node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Inventory {
    pub instances: Vec<u64>,
}

/// A node requests its inventory from the Hub on its own subject.
pub fn inventory_subject(prefix: &str, node: &str) -> String {
    format!("{prefix}.agent.{node}.conn_inventory")
}

/// An invalidation after the Hub commits an inventory change.
pub fn inventory_changed(prefix: &str) -> String {
    format!("{prefix}.conn.inventory_changed")
}

/// The node that owns this subject supplies the observation. Consumers obtain the node from the subject.
pub fn observation_subject(prefix: &str, node: &str) -> String {
    format!("{prefix}.agent.{node}.conn_observations")
}

/// The one short real message a provider rollout asks of its first machine ([`crate::action::CONN_MESSAGE`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Message {
    /// The machine's own Conn Server.
    pub environment_id: String,
    /// The CLI by its [`crate::provider_cli::CLIS`] name.
    pub cli: String,
    /// The exact model ID, never a family name.
    pub model: String,
    /// The AI Router's URL. A provider that sends inference anywhere else sends nothing.
    pub router: String,
}

/// Error code of a [`Message`] that got no answer: the versions under test failed it.
pub const MESSAGE_FAILED: &str = "conn.message_failed";
/// Error code of a [`Message`] that provably never went out: the Conn Server cannot be reached, is too old, or its
/// provider is off or not on the managed path. It says nothing about the versions. An outcome that is not known, such
/// as a lost answer, never has this code.
pub const MESSAGE_UNAVAILABLE: &str = "conn.message_unavailable";
/// How long the Agent waits for Conn Server's answer: Conn's own limit of 120 seconds, and room for its reply.
pub const MESSAGE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(150);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Observation {
    pub instance_id: u64,
    pub event_id: String,
    pub thread_id: String,
    pub project_id: String,
    pub delegated: bool,
    pub occurred_at: DateTime<Utc>,
    pub initial: bool,
    #[serde(flatten)]
    pub event: Event,
}

impl Observation {
    /// Which event of its node's Instance this tells. Not how it tells it: an agent that starts anew tells what it finds again,
    /// at another time and as part of its first look, and that is the same event.
    ///
    /// The Hub keeps this for every observation its extensions took, for as long as the Instance exists. So it must stay the
    /// same for the same event in every release.
    #[must_use]
    pub fn identity(&self) -> String {
        let Self {
            instance_id: _,
            event_id,
            thread_id,
            project_id: _,
            delegated,
            occurred_at: _,
            initial: _,
            event,
        } = self;
        let told = serde_json::to_vec(&(thread_id, delegated, event_id, event))
            .expect("Conn observations are JSON");
        HEXLOWER.encode(&Sha256::digest(told))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    /// The run ended. The agent may still be at work: see [`Event::WorkSettled`].
    TurnFinished {
        run_id: String,
    },
    /// The thread's work is settled after a run ended: the node asked Conn Server
    /// (`conn_thread_wait` with `untilDelegatedWorkSettled`) and it answered. No run is active
    /// or queued, no request is pending, no subagent works or owes its result, and no awaited
    /// background command or monitor runs. `run_id` is the run Conn names as the result.
    WorkSettled {
        run_id: String,
    },
    /// Conn Server refused, for good, to report when this thread's work settles after the run
    /// `run_id` ended (the session or the tool was refused). `message` is Conn's refusal,
    /// without secrets.
    WaitRefused {
        run_id: String,
        message: String,
    },
    TurnFailed {
        run_id: String,
        error_class: Option<String>,
        error_code: Option<String>,
        /// Why, as Conn Server typed it. `None` from an older Conn Server or agent, which means
        /// [`TurnFailureReason::Unknown`].
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error_reason: Option<TurnFailureReason>,
    },
    Input {
        request_id: String,
        run_id: Option<String>,
    },
    Approval {
        request_id: String,
        run_id: Option<String>,
    },
    Cleared {
        request_id: String,
    },
    /// What is true of the chat now, whole: it takes the place of every earlier one, and whoever hears it for the first time
    /// needs no other. It is no result of a turn. Only the message bus carries it ([`crate::ask::CHAT`]).
    Current {
        /// The chat's newest run.
        run_id: String,
        standing: Standing,
        /// Every open question and approval, oldest first. Any other one was answered or dropped.
        requests: Vec<OpenRequest>,
    },
}

/// How a chat's newest run stands ([`Event::Current`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Standing {
    /// It goes on.
    Running,
    /// It was stopped, or a Conn Server that started again knows nothing of it. Other work of the chat may go on.
    Stopped,
    /// It finished or failed. Other work of the chat may go on.
    Ended,
    /// Nothing of the chat goes on ([`Event::WorkSettled`]).
    Settled,
    /// Nobody can tell: its Conn Server is gone.
    Unreachable,
}

/// One open request of an [`Event::Current`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenRequest {
    pub request_id: String,
    pub kind: RequestKind,
    pub run_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequestKind {
    Input,
    Approval,
}

/// What stands for Conn's own words in an [`Event::WaitRefused`] that tells only the status.
pub const WAIT_REFUSED: &str = "Conn Server refused to report when the agent's work settles.";

impl Event {
    /// The event without the text that Conn Server is free to choose. `word` leaves an error's class or code only when it is
    /// one plain word. This is all that a node tells over the message bus.
    #[must_use]
    pub fn status(&self, word: impl Fn(&str) -> Option<String>) -> Self {
        let mut event = self.clone();
        match &mut event {
            Self::TurnFailed {
                error_class,
                error_code,
                ..
            } => {
                for text in [error_class, error_code] {
                    *text = text.as_deref().and_then(&word);
                }
            }
            Self::WaitRefused { message, .. } => WAIT_REFUSED.clone_into(message),
            _ => {}
        }
        event
    }
}

/// Whether the run `later` came after `run` on the same thread, by Conn's `run:<thread>:<n>`. `run` has ended then.
#[must_use]
pub fn is_later_run(later: &str, run: &str) -> bool {
    let place = |run: &str| {
        let (thread, n) = run.strip_prefix("run:")?.rsplit_once(':')?;
        Some((thread.to_owned(), n.parse::<u64>().ok()?))
    };
    place(later)
        .zip(place(run))
        .is_some_and(|((a, later), (b, run))| a == b && later > run)
}

/// The largest receipt file a node reads, in bytes. A larger one reads as [`ReceiptFile::Invalid`].
pub const MAX_RECEIPT_BYTES: usize = 128 * 1024;

/// The host only reads the file. The Tasks extension owns receipt schema validation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", content = "text", rename_all = "snake_case")]
pub enum ReceiptFile {
    Missing,
    Invalid,
    Unreadable,
    Present(String),
}

/// Cumulative counts from Conn's sidecar usage route.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Tokens {
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub cache_creation_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_tokens: u64,
    pub other_input_tokens: u64,
    pub other_output_tokens: u64,
    pub turns: u64,
}

/// Usage attributed to one provider and model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelUsage {
    pub provider: String,
    pub model: String,
    #[serde(flatten)]
    pub tokens: Tokens,
}

/// Where a thread's USD cost came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CostSource {
    ProviderReported,
    Unreported,
    Estimated,
}

/// A thread's cumulative usage from Conn, with optional Hub cost estimation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Usage {
    pub thread_id: String,
    pub totals: Tokens,
    pub models: Vec<ModelUsage>,
    pub turns_without_usage: u64,
    pub cost_usd: Option<f64>,
    pub cost_source: CostSource,
}

/// Live activity of a thread, read with Conn's existing `conn_thread_read` and
/// `conn_thread_wait` tools. It shows progress inside a run that has not finished yet, and
/// whether the thread still holds delegated work. Every field is optional: an older agent or
/// Conn Server leaves it out.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadActivity {
    /// The status of the active run, else of the latest run (`idle` with no run).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// The run that is still live (`preparing`, `starting`, `running` or `waiting`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_run_id: Option<String>,
    /// The runs of the thread.
    #[serde(default)]
    pub run_count: u64,
    /// The thread's visible turn items. A run in flight adds them as it works.
    #[serde(default)]
    pub item_count: u64,
    /// When the thread last changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    /// RFC 3339 time of the last work progress reported by Conn, including delegated work.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_work_progress_at: Option<String>,
    /// Whether Conn answered that the thread's delegated work is settled
    /// (`conn_thread_wait` with `untilDelegatedWorkSettled`). `None` when it was not asked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_settled: Option<bool>,
    /// The newest run of the thread. Another run than the one asked about superseded it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_run_id: Option<String>,
    /// The state of exactly the run the caller asked about.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<RunState>,
}

/// One run's state, from Conn Server's `GET /api/orbit/threads/{threadId}/runs/{runId}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunState {
    pub run_id: String,
    pub status: String,
    /// When the run ended. A lost event is dated by it, never by the read that found it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_class: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_reason: Option<TurnFailureReason>,
    /// Where the run's work stands. `None` from a Conn Server or agent that does not say: then a run that was cut off may
    /// still go on in another one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work: Option<RunWork>,
}

/// Where the work of a run stands. A Conn Server restart cuts a run and goes on with it in a later one, and the notice of
/// background work that ended starts one too. Nobody sent those a message, so they are the first run's work.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunWork {
    /// The run that somebody's message started.
    pub first_run_id: String,
    /// The newest run that has the work, which is the first one while no other took it over.
    pub last_run_id: String,
    /// The status of that newest run.
    pub status: String,
}

impl ThreadActivity {
    /// Whether Conn reports a live run or delegated work it still waits for.
    #[must_use]
    pub fn busy(&self) -> bool {
        self.live_run() || self.work_settled == Some(false)
    }

    /// Whether Conn reports a live run.
    #[must_use]
    pub fn live_run(&self) -> bool {
        self.active_run_id.is_some()
            || matches!(
                self.status.as_deref(),
                Some("preparing" | "starting" | "running" | "waiting")
            )
    }
}

/// A thread's cumulative line diff: through its latest completed checkpoint, or, when the call named
/// a base commit, its checkout as it is now against that commit. `turns` counts the completed
/// checkpoints either way.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LineDiff {
    pub thread_id: String,
    pub turns: u64,
    pub files: u64,
    pub additions: u64,
    pub deletions: u64,
}

/// The largest `GET /api/orbit/work` body an Orbit Agent passes on. Conn Server lists at most 32
/// checkouts, each with at most 100 paths and 20 commits; the answer, encoded again, stays under
/// 1 MiB, one NATS message. A larger body is refused, never cut.
pub const MAX_WORK_BYTES: usize = 768 * 1024;

/// Conn Server's `GET /api/orbit/work` answer: the unsaved work of every checkout Conn knows in a task
/// Instance, project roots and thread worktrees. The Orbit Agent passes it on unchanged in meaning.
/// `state` is Conn Server's own summary, and it is **not** a proof of clean work: a checkout that is
/// not a repository (`work: null`, `reason: "not_a_repository"`) and an empty `checkouts` list
/// both leave it `clean`. A reader that must know the work is safe checks each checkout it
/// expects.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Work {
    /// When Conn Server read the checkouts.
    pub read_at: String,
    pub state: WorkSummary,
    /// The checkouts read, sorted by path. At most Conn Server's limit (32).
    #[serde(default)]
    pub checkouts: Vec<WorkCheckout>,
    /// Conn Server left checkouts unread. An unread checkout may hold work.
    #[serde(default)]
    pub truncated: bool,
}

/// Conn Server's summary of all checkouts read. A summary this agent does not know reads as
/// [`WorkSummary::Unknown`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkSummary {
    Clean,
    Dirty,
    #[serde(other)]
    Unknown,
}

/// One checkout row of [`Work`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkCheckout {
    pub path: String,
    /// The Conn project that owns the checkout; `None` when Conn names none.
    #[serde(default)]
    pub project_id: Option<String>,
    /// The threads whose worktree this is; empty for a project root.
    #[serde(default)]
    pub thread_ids: Vec<String>,
    /// The checkout's work; `None` when Conn Server could not read it, see `reason`.
    #[serde(default)]
    pub work: Option<CheckoutWork>,
    /// Why `work` is `None`: `not_a_repository` or `git_failed`, or a reason a newer Conn Server
    /// adds.
    #[serde(default)]
    pub reason: Option<String>,
}

/// The unsaved work of one checkout, as `conn-vcs` reads it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckoutWork {
    pub state: CheckoutState,
    /// The checked-out branch; `None` when HEAD is detached.
    #[serde(default)]
    pub branch: Option<String>,
    /// `None` before the first commit.
    #[serde(default)]
    pub head_commit: Option<String>,
    #[serde(default)]
    pub has_remote: bool,
    #[serde(default)]
    pub has_upstream: bool,
    #[serde(default)]
    pub ahead_of_upstream: u64,
    #[serde(default)]
    pub behind_upstream: u64,
    #[serde(default)]
    pub unpushed: Unpushed,
    #[serde(default)]
    pub uncommitted: Uncommitted,
    #[serde(default)]
    pub stashes: u64,
}

/// Whether anything in one checkout would be lost if it went away. A state this agent does not
/// know reads as [`CheckoutState::Unknown`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckoutState {
    Clean,
    Dirty,
    /// Dirty, with unmerged paths: staging one would mark its conflict resolved. A reader that
    /// does not know this state reads it as unknown.
    Conflicted,
    #[serde(other)]
    Unknown,
}

/// Commits on local branches that no remote branch holds.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Unpushed {
    #[serde(default)]
    pub count: u64,
    /// Of those, the ones reachable from HEAD.
    #[serde(default)]
    pub head: u64,
    #[serde(default)]
    pub branches: Vec<UnpushedBranch>,
    /// HEAD's unpushed commits, newest first, at most 20.
    #[serde(default)]
    pub commits: Vec<UnpushedCommit>,
    /// More branches or commits exist than are listed.
    #[serde(default)]
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnpushedBranch {
    pub name: String,
    pub count: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnpushedCommit {
    pub sha: String,
    pub subject: String,
}

/// Changed files, each untracked one by its own name. Only another repository inside this one that
/// holds work, such as a submodule, or a new folder an older Conn Server reports, ends in `/`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Uncommitted {
    #[serde(default)]
    pub files: u64,
    #[serde(default)]
    pub insertions: u64,
    #[serde(default)]
    pub deletions: u64,
    /// At most 100.
    #[serde(default)]
    pub paths: Vec<String>,
    #[serde(default)]
    pub truncated: bool,
    /// Conn Server vouches for the paths: each names one file exactly, and an unmerged one would
    /// show as [`CheckoutState::Conflicted`]. An older Conn Server or agent leaves it out, which
    /// proves neither.
    #[serde(default)]
    pub exact: bool,
}

/// The task history shape version this node reads: Conn Server's `TASK_HISTORY_VERSION`
/// (`conn-engine/src/task_history.rs`). A page of any other version is refused.
pub const TASK_HISTORY_VERSION: u32 = 1;

/// One entry of a thread's task history export, as Conn Server's allowlist builds it
/// (`conn-engine/src/task_history.rs`, `project`): only user messages, assistant messages and
/// proposed plans, each with the named fields only. An unknown field or value is refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HistoryItem {
    pub item_id: String,
    pub run_id: Option<String>,
    #[serde(rename = "type")]
    pub kind: HistoryItemKind,
    pub role: HistoryRole,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<HistoryStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    /// `None` exactly when Conn dropped the text from its store ([`Self::text_omitted`]).
    pub text: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub text_omitted: bool,
    /// User messages only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_by: Option<HistoryActor>,
    /// User messages only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_intent: Option<HistoryInputIntent>,
    /// Assistant messages only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<HistoryPhase>,
    /// User and assistant messages; never a proposed plan.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachment_count: Option<u64>,
    /// Assistant messages and proposed plans; never a user message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub streaming: Option<bool>,
}

impl HistoryItem {
    /// Whether the entry has exactly the fields Conn's allowlist gives its type.
    #[must_use]
    pub fn well_formed(&self) -> bool {
        let text = self.text.is_some() != self.text_omitted;
        let shape = match self.kind {
            HistoryItemKind::UserMessage => {
                self.role == HistoryRole::User
                    && self.phase.is_none()
                    && self.attachment_count.is_some()
                    && self.streaming.is_none()
            }
            HistoryItemKind::AssistantMessage => {
                self.role == HistoryRole::Assistant
                    && self.created_by.is_none()
                    && self.input_intent.is_none()
                    && self.attachment_count.is_some()
                    && self.streaming.is_some()
            }
            HistoryItemKind::ProposedPlan => {
                self.role == HistoryRole::Assistant
                    && self.created_by.is_none()
                    && self.input_intent.is_none()
                    && self.phase.is_none()
                    && self.attachment_count.is_none()
                    && self.streaming.is_some()
            }
        };
        text && shape && !self.item_id.is_empty()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryItemKind {
    UserMessage,
    AssistantMessage,
    ProposedPlan,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryRole {
    User,
    Assistant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryStatus {
    Idle,
    Pending,
    Running,
    Waiting,
    Completed,
    Failed,
    Cancelled,
    Interrupted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryActor {
    User,
    Agent,
    System,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryInputIntent {
    TurnStart,
    QueuedTurn,
    Steer,
    PromotedQueuedToSteer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryPhase {
    Commentary,
    PartialAnswer,
    FinalAnswer,
}

/// The thread that delegated a thread: its environment and thread IDs only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct DelegatedFrom {
    pub environment_id: String,
    pub thread_id: String,
}

/// One thread a task thread delegated to, as Conn Server's `/children` lists it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HistoryChild {
    pub thread_id: String,
    pub project_id: Option<String>,
    pub created_at: Option<String>,
    pub archived: bool,
    pub delegated_from: Option<DelegatedFrom>,
}

/// One page of `GET /api/orbit/threads/{threadId}/export`, decoded field by field. The node
/// never passes Conn's JSON on: it reads it into these types and sends them.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HistoryExportPage {
    pub version: u32,
    pub thread_id: String,
    pub delegated_from: Option<DelegatedFrom>,
    pub items: Vec<HistoryItem>,
    pub omitted_items: u64,
    pub next_cursor: Option<String>,
    pub has_more: bool,
}

/// One page of `GET /api/orbit/threads/{threadId}/children`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct HistoryChildrenPage {
    pub version: u32,
    pub thread_id: String,
    pub environment_id: String,
    pub children: Vec<HistoryChild>,
    pub next_cursor: Option<String>,
    pub has_more: bool,
}

/// The task checkout of a macOS VM as its Conn Server sees it: `/etc/synthetic.conf` maps `/srv` there. In a Linux
/// container it is [`crate::INSTANCE_WORKSPACE`].
pub const MAC_WORKSPACE_ROOT: &str = "/Users/Shared/srv/workspace";

/// The project id of the task checkout at `workspace`, the path Conn Server sees: Conn Server's own id for a
/// project root (`conn-engine` `project_id`, FNV-1a 64 of the root). It is the id the retired `project add` gave
/// the checkout's row, so an Instance that still has that row keeps its threads under it, and an Instance without
/// one names the same id on every launch, as a retried launch must.
#[must_use]
pub fn workspace_project_id(workspace: &str) -> String {
    let hash = workspace
        .bytes()
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
        });
    format!("project:{hash:016x}")
}

/// One event of a task for the thread that owns it: the body of Conn Server's `POST /api/orbit/tasks/deliver`
/// (`conn/apps/server/docs/orbit-sidecar.md`). A retry sends the same body again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskDelivery {
    pub environment_id: String,
    pub thread_id: String,
    /// Names the event. Conn Server wakes a thread once per key, so no two events share one.
    pub event_key: String,
    /// The Hub's rising outbox number, from 1.
    pub sequence: u64,
    pub event_kind: TaskEventKind,
    /// Whether the event wakes the thread.
    pub wake: bool,
    pub task: DeliveredTask,
}

/// What a [`TaskDelivery`] tells. `merged` and `cancelled` are a task's last event for its owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskEventKind {
    StateChanged,
    OwnerUnbound,
    InstanceReady,
    ImplementFinished,
    ReviewFinished,
    PostPublishAttention,
    TurnStalled,
    TurnFailed,
    NeedsAttention,
    MergeHeld,
    PrPublished,
    StartFailed,
    CheckFailed,
    PublishFailed,
    Merged,
    Cancelled,
}

impl TaskEventKind {
    /// The wire word, as serde writes it.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::StateChanged => "state_changed",
            Self::OwnerUnbound => "owner_unbound",
            Self::InstanceReady => "instance_ready",
            Self::ImplementFinished => "implement_finished",
            Self::ReviewFinished => "review_finished",
            Self::PostPublishAttention => "post_publish_attention",
            Self::TurnStalled => "turn_stalled",
            Self::TurnFailed => "turn_failed",
            Self::NeedsAttention => "needs_attention",
            Self::MergeHeld => "merge_held",
            Self::PrPublished => "pr_published",
            Self::StartFailed => "start_failed",
            Self::CheckFailed => "check_failed",
            Self::PublishFailed => "publish_failed",
            Self::Merged => "merged",
            Self::Cancelled => "cancelled",
        }
    }

    /// Keep the agent RPC readable during rolling upgrades. Older agents decode a closed enum
    /// and forward the wake bit and attention reason independently of the kind.
    #[must_use]
    pub fn for_agent(self) -> Self {
        match self {
            Self::TurnFailed | Self::NeedsAttention | Self::MergeHeld => Self::StateChanged,
            Self::StateChanged
            | Self::OwnerUnbound
            | Self::InstanceReady
            | Self::ImplementFinished
            | Self::ReviewFinished
            | Self::PostPublishAttention
            | Self::TurnStalled
            | Self::PrPublished
            | Self::StartFailed
            | Self::CheckFailed
            | Self::PublishFailed
            | Self::Merged
            | Self::Cancelled => self,
        }
    }

    /// Whether the outbox event wakes the owner. Receivers use [`TaskDelivery::wake`] directly.
    #[must_use]
    pub fn wakes(self) -> bool {
        !matches!(self, Self::StateChanged | Self::OwnerUnbound)
    }
}

/// The task of a [`TaskDelivery`] as it stood at the event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeliveredTask {
    /// The Hub's record ID. Only this field holds it: text for the thread names the task by `task_key`.
    pub task_id: i64,
    pub task_key: String,
    pub project_slug: String,
    pub title: String,
    pub mode: String,
    pub status: String,
    pub stage: String,
    pub gate: Option<String>,
    /// From 1, among the owner's tasks that wait for its task slot.
    pub queue_position: Option<u32>,
    pub chain_index: Option<u32>,
    pub chain_total: Option<u32>,
    pub chain_complete: bool,
    pub needs_attention: bool,
    pub attention_reason: Option<String>,
    pub task_instance_environment_id: Option<String>,
    pub task_instance_project_id: Option<String>,
    pub branch: Option<String>,
    pub commit: Option<String>,
    pub pull_request: Option<DeliveredPullRequest>,
    pub next_task_key: Option<String>,
    pub summary: Option<String>,
    /// The agent turn that runs now. Conn Server attaches it to the owner thread as a subagent. An older Hub leaves it
    /// out, and an older agent or Conn Server drops it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_agent: Option<DeliveredAgent>,
    /// The turn that this event brings the result of. Its task instance sleeps, so Conn Server cannot read it there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_agent: Option<FinishedAgent>,
    /// RFC 3339 in UTC with nine fraction digits.
    pub updated_at: String,
}

/// An agent turn that ended, with what it left.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FinishedAgent {
    #[serde(flatten)]
    pub agent: DeliveredAgent,
    pub status: TurnEnd,
    /// The run's last reply, redacted, or why there is none.
    pub summary: String,
    /// The Hub sent the run its prompt, so the thread gets the turn with its result also when it never had it. Otherwise
    /// the result is only for a subagent the thread has: its own message, or the agent's background work, started the run.
    #[serde(default)]
    pub attach: bool,
}

/// How the run of a [`FinishedAgent`] ended, in Conn's words for a delegated task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnEnd {
    Completed,
    Failed,
    Interrupted,
}

/// A task agent's turn: the run and thread on the task instance's own Conn Server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeliveredAgent {
    pub environment_id: String,
    pub thread_id: String,
    pub run_id: String,
    /// `implementer` or `reviewer`.
    pub role: String,
    pub title: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveredPullRequest {
    pub number: u64,
    pub url: String,
    pub head: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The digests that the Hub of `b2df50801` noted for these events. A record of it counts for as long as its Instance exists.
    #[test]
    fn an_identity_is_the_one_every_hub_noted() {
        let failed = |code: &str| Event::TurnFailed {
            run_id: "r1".into(),
            error_class: Some("provider_error".into()),
            error_code: Some(code.into()),
            error_reason: None,
        };
        let refused = Event::WaitRefused {
            run_id: "r1".into(),
            message: "synthetic words".into(),
        };
        for (name, event, noted) in [
            (
                "refused",
                refused,
                "8e0ee7b4d02f84ed272e38bb3dcd46355ae196323e8d2ad0b1d490301de21946",
            ),
            (
                "failed",
                failed("synthetic words"),
                "4abf3de748b3b736390a2f4c9e018f2fb06f7146b03c4fd70407434d0155b12a",
            ),
            (
                "plain",
                failed("overloaded"),
                "0f06c6b41156a17a60bbfed2f7fd4c705094d64954a1e27c0d8b1728f2f8b2fb",
            ),
        ] {
            for initial in [false, true] {
                let observation = Observation {
                    instance_id: 7 + u64::from(initial),
                    event_id: name.into(),
                    thread_id: "thread".into(),
                    project_id: format!("project {initial}"),
                    delegated: false,
                    occurred_at: Utc::now(),
                    initial,
                    event: event.clone(),
                };
                assert_eq!(observation.identity(), noted, "{name}");
            }
        }
    }

    #[test]
    fn a_later_run_is_one_of_the_same_thread_with_a_higher_number() {
        assert!(is_later_run("run:a:b:10", "run:a:b:9"));
        for (later, run) in [
            ("run:a:1", "run:a:1"),
            ("run:a:1", "run:a:2"),
            ("run:b:2", "run:a:1"),
            ("run-2", "run-1"),
            ("run:a:x", "run:a:1"),
        ] {
            assert!(!is_later_run(later, run), "{later} {run}");
        }
    }

    #[test]
    fn a_status_keeps_no_text_that_conn_server_chose() {
        let word = |text: &str| (!text.contains(' ')).then(|| text.to_owned());
        let failed = |class: &str, code: Option<&str>| Event::TurnFailed {
            run_id: "r1".into(),
            error_class: Some(class.into()),
            error_code: code.map(str::to_owned),
            error_reason: Some(TurnFailureReason::ServerError),
        };
        let told = failed("provider_error", Some("some words")).status(word);
        assert_eq!(told, failed("provider_error", None));
        let refused = |message: &str| Event::WaitRefused {
            run_id: "r1".into(),
            message: message.into(),
        };
        assert_eq!(refused("some words").status(word), refused(WAIT_REFUSED));
        let current = Event::Current {
            run_id: "r1".into(),
            standing: Standing::Running,
            requests: vec![OpenRequest {
                request_id: "q1".into(),
                kind: RequestKind::Approval,
                run_id: None,
            }],
        };
        assert_eq!(current.status(word), current);
        let wire = serde_json::json!({"type": "current", "run_id": "r1", "standing": "running",
            "requests": [{"request_id": "q1", "kind": "approval", "run_id": null}]});
        assert_eq!(serde_json::to_value(&current).unwrap(), wire);
    }

    /// The ids `conn-engine` `project_id` gives these roots, the ids `project add` gave their rows.
    #[test]
    fn the_workspace_project_id_is_conn_servers_id_for_the_root() {
        assert_eq!(
            workspace_project_id(crate::INSTANCE_WORKSPACE),
            "project:697001a97dde0d09"
        );
        assert_eq!(
            workspace_project_id(MAC_WORKSPACE_ROOT),
            "project:50f7c518676ca542"
        );
    }

    /// The request in `conn/apps/server/docs/orbit-sidecar.md`, with an event kind the Hub sends.
    #[test]
    fn a_task_delivery_is_the_body_conn_server_documents() {
        let wire = serde_json::json!({
            "environmentId": "env-1", "threadId": "t1", "eventKey": "gate:9", "sequence": 812,
            "eventKind": "review_finished", "wake": true,
            "task": {"taskId": 41, "taskKey": "ACME-3", "projectSlug": "acme", "title": "Fix the menu",
                "mode": "manual", "status": "reviewing", "stage": "reviewing", "gate": "review_finished",
                "queuePosition": null, "chainIndex": 1, "chainTotal": 2, "chainComplete": false,
                "needsAttention": false, "attentionReason": null, "taskInstanceEnvironmentId": "env-2",
                "taskInstanceProjectId": "project:697001a97dde0d09", "branch": "menu", "commit": "abc123",
                "pullRequest": {"number": 7, "url": "https://github.com/acme/app/pull/7", "head": "abc123"},
                "nextTaskKey": "ACME-4", "summary": "The review approved the change.",
                "updatedAt": "2026-01-01T00:00:00Z"}
        });
        let delivery: TaskDelivery = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(&delivery).unwrap(), wire);
        // An older Hub names no agent, and a task without a running turn sends none.
        assert_eq!(delivery.task.active_agent, None);

        let mut wire = wire;
        wire["eventKind"] = "state_changed".into();
        wire["wake"] = false.into();
        wire["task"]["activeAgent"] = serde_json::json!({
            "environmentId": "env-2", "threadId": "t2", "runId": "run:t2:1", "role": "reviewer",
            "title": "Reviewer agent · Fix the menu"});
        let delivery: TaskDelivery = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(
            delivery.task.active_agent.as_ref().unwrap().run_id,
            "run:t2:1"
        );
        assert_eq!(serde_json::to_value(&delivery).unwrap(), wire);
        let mut ended = wire["task"]["activeAgent"].clone();
        wire["task"]["activeAgent"] = serde_json::Value::Null;
        let delivery: TaskDelivery = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(delivery.task.active_agent, None);
        assert_eq!(delivery.task.finished_agent, None);

        ended["status"] = "completed".into();
        ended["summary"] = "The menu is fixed.".into();
        ended["attach"] = true.into();
        wire["task"]["finishedAgent"] = ended.clone();
        let delivery: TaskDelivery = serde_json::from_value(wire).unwrap();
        let finished = delivery.task.finished_agent.unwrap();
        assert_eq!(finished.status, TurnEnd::Completed);
        assert_eq!(serde_json::to_value(finished).unwrap(), ended);
    }

    #[test]
    fn outbox_kinds_keep_their_wake_policy_and_agent_vocabulary() {
        use TaskEventKind as Kind;
        for (kind, wakes) in [
            (Kind::StateChanged, false),
            (Kind::OwnerUnbound, false),
            (Kind::InstanceReady, true),
            (Kind::ImplementFinished, true),
            (Kind::ReviewFinished, true),
            (Kind::PostPublishAttention, true),
            (Kind::TurnStalled, true),
            (Kind::TurnFailed, true),
            (Kind::NeedsAttention, true),
            (Kind::MergeHeld, true),
            (Kind::PrPublished, true),
            (Kind::StartFailed, true),
            (Kind::CheckFailed, true),
            (Kind::PublishFailed, true),
            (Kind::Merged, true),
            (Kind::Cancelled, true),
        ] {
            assert_eq!(serde_json::to_value(kind).unwrap(), kind.as_str());
            assert_eq!(kind.wakes(), wakes, "{kind:?}");
            let agent_kind = if matches!(
                kind,
                Kind::TurnFailed | Kind::NeedsAttention | Kind::MergeHeld
            ) {
                Kind::StateChanged
            } else {
                kind
            };
            assert_eq!(kind.for_agent(), agent_kind);
        }
    }
}
