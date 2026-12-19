//! Hub-first resolution of a task-agent conversation link, shared by Conn Desktop and iPhone.
//!
//! A task agent's thread lives on the task's Instance. Opening it the ordinary way (a cached
//! environment, a held session, a wake) can wake a sleeping Instance or contact a Station that is
//! gone. [`AgentLinkResolver`] asks Hub first and returns what the link may open:
//!
//! - [`AgentLinkDisposition::Live`] only when a fresh `GET /api/v1/tasks/{task}` says the Instance
//!   is awake, set up and its Station usable for this caller ([`HubTaskState::is_station_ready`]),
//!   and `GET /api/v1/tasks/{task}/agents` names the thread as one of the task's agent
//!   conversations on that same environment.
//! - [`AgentLinkDisposition::History`] in every other readable case: the Instance is asleep,
//!   removed, not ready, the task ended, or the link's environment or thread does not match what
//!   Hub records. It carries the task, agent and attempt coordinates and the retained history
//!   states from `GET /api/v1/tasks/{task}/history` (`complete`, `incomplete`, `unavailable`,
//!   `archived`).
//! - [`AgentLinkDisposition::Revoked`] when Hub refuses the caller (401 or 403) or no longer has
//!   the task (a 404 from `GET /api/v1/tasks/{task}` itself; a 404 from a read below the task
//!   is an [`AgentLinkError`], since an older Gateway answers it for a route it lacks).
//! - [`AgentLinkError`] when Hub could not be asked or answered off the contract. It fails closed:
//!   it never means revoked, and the caller must not fall back to a wake or a Station.
//!
//! The resolver is passive. It sends only the `GET` reads above plus, for a bare thread link, the
//! fleet and task lists. It holds no Station handle and never sends `POST /instances/{id}/wake`.
//! It caches nothing, so every answer comes from a fresh Hub read. Error messages carry Hub's
//! own message or a fixed text, never a request header or token.

use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;

use crate::client::{OrbitTasksClient, TasksError, TasksErrorReason};
use crate::gateway::{GatewayRequest, GatewayTransport};
use crate::tasks::{
    ConversationRef, HubTaskState, TaskAgent, TaskDetail, TaskEnvironment, TaskLane,
    TasksListQuery, decode_error_envelope, try_decode_task_detail,
};

/// The most history pages read to find one link's attempts.
const HISTORY_MAX_PAGES: usize = 5;
/// Hub's `task:history` page maximum.
const HISTORY_PAGE_LIMIT: u8 = 20;
/// The most task list pages read to find the task of a bare thread link's Instance.
const TASK_LIST_MAX_PAGES: usize = 10;

/// What a link names. `task_id` comes from the surface that showed the link (the Tasks panel);
/// without it, the task is found only through Hub's fleet and task records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentLinkTarget {
    pub task_id: Option<i64>,
    pub environment_id: String,
    pub thread_id: String,
    /// Hub's agent record ID, when the link names one.
    pub agent_id: Option<i64>,
    /// Hub's attempt ID (`attempts[].id` of `task:history`), when the link names one.
    pub attempt_id: Option<i64>,
}

impl AgentLinkTarget {
    /// A link to `thread_id` on `environment_id` of task `task_id`.
    #[must_use]
    pub fn task(
        task_id: i64,
        environment_id: impl Into<String>,
        thread_id: impl Into<String>,
    ) -> Self {
        Self {
            task_id: Some(task_id),
            environment_id: environment_id.into(),
            thread_id: thread_id.into(),
            agent_id: None,
            attempt_id: None,
        }
    }

    /// A saved thread link without a task.
    #[must_use]
    pub fn thread(environment_id: impl Into<String>, thread_id: impl Into<String>) -> Self {
        Self {
            task_id: None,
            environment_id: environment_id.into(),
            thread_id: thread_id.into(),
            agent_id: None,
            attempt_id: None,
        }
    }

    #[must_use]
    pub fn with_agent(mut self, agent_id: i64) -> Self {
        self.agent_id = Some(agent_id);
        self
    }

    #[must_use]
    pub fn with_attempt(mut self, attempt_id: i64) -> Self {
        self.attempt_id = Some(attempt_id);
        self
    }
}

/// What a link may open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentLinkDisposition {
    /// Open the conversation on its live Station.
    Live(LiveAgentLink),
    /// Show Hub's retained history; do not wake the Instance or contact its Station.
    History(AgentLinkHistory),
    /// Hub refused the caller or no longer has the task: clear the link.
    Revoked(AgentLinkRevoked),
    /// A bare thread link whose environment Hub ties to no task: not a task-agent link.
    NotTaskAgent(NotTaskAgent),
}

/// A conversation Hub just confirmed reachable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveAgentLink {
    pub task_id: i64,
    pub agent_id: i64,
    pub conversation: ConversationRef,
}

/// Why a link opens history instead of a live conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HistoryReason {
    /// Hub reports the Instance asleep. Opening the history never wakes it.
    Asleep,
    /// The Instance is removed or being removed.
    Gone,
    /// The task ended; Hub no longer reports a live Station for it.
    Ended,
    /// The Instance is awake but Hub does not report it set up with a usable Station.
    NotReady,
    /// The link's environment or thread is not the agent conversation Hub records for the task.
    Mismatch,
}

/// The availability of one attempt's retained conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AgentHistoryState {
    /// Hub stored a complete export (`complete`).
    Available,
    /// Hub stored an export Station could not capture fully (`incomplete`).
    Incomplete,
    /// Hub stored no export for the attempt, or none matches the link.
    Unavailable,
    /// `task:archive` deleted the task's history.
    Archived,
}

impl AgentHistoryState {
    fn of(status: Option<&str>) -> Self {
        match status {
            Some("complete") => Self::Available,
            Some("incomplete") => Self::Incomplete,
            Some("archived") => Self::Archived,
            // `unavailable`, or a status this version does not name: nothing to show.
            _ => Self::Unavailable,
        }
    }
}

/// One attempt of the linked agent, as `task:history` lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentHistoryAttempt {
    pub attempt_id: i64,
    pub agent_id: i64,
    pub subtask_id: Option<i64>,
    pub conversation: Option<ConversationRef>,
    pub state: AgentHistoryState,
    /// Hub's capture reason for an incomplete export.
    pub reason: Option<String>,
}

/// Where a link's retained history is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentLinkHistory {
    pub task_id: i64,
    /// The agent Hub ties the link to, if any.
    pub agent_id: Option<i64>,
    /// The linked attempt: the one the link names, or the newest attempt on the link's thread.
    pub attempt_id: Option<i64>,
    /// The link as given.
    pub conversation: ConversationRef,
    pub reason: HistoryReason,
    /// The linked attempt's state; `Unavailable` when Hub lists no attempt for the link.
    pub state: AgentHistoryState,
    /// The linked agent's attempts, oldest first, as far as the pages read reach.
    pub attempts: Vec<AgentHistoryAttempt>,
}

/// Why Hub refused a link.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RevokedReason {
    /// 403 `peer.identity_unknown`: this device is not an active Orbit Node.
    NotANode,
    /// 403 `node_access.required`: no access edge, or it was revoked.
    AccessRequired,
    /// 401: Hub did not accept the caller.
    Unauthenticated,
    /// Another 403.
    Denied,
    /// 404: Hub has no such task (deleted, or a task the caller cannot see).
    TaskNotFound,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentLinkRevoked {
    pub task_id: Option<i64>,
    pub reason: RevokedReason,
    pub message: String,
}

/// Why Hub ties a bare thread link to no task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NotTaskAgent {
    /// Hub lists no server with the link's environment.
    EnvironmentNotListed,
    /// The environment is a Node's server, not an Instance's.
    NotAnInstance,
    /// No task Hub lists holds the environment's Instance.
    NoTask,
}

/// Why Hub could not be asked. Never a revocation; never a reason to wake or contact a Station.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AgentLinkErrorReason {
    /// No transport, a timeout, or the Gateway did not answer.
    Unreachable,
    /// The Gateway answered something this contract does not describe.
    InvalidResponse,
    /// The Gateway answered another error status, such as 409 `extension.disabled` or a 5xx.
    Gateway,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct AgentLinkError {
    pub reason: AgentLinkErrorReason,
    pub message: String,
}

pub type AgentLinkResult = Result<AgentLinkDisposition, AgentLinkError>;

/// Why one Hub read gave no body, before it becomes a disposition or an error.
enum Refusal {
    /// Hub refused the caller or has no such task.
    Refused(RevokedReason, String),
    /// Hub could not be asked, or answered off the contract.
    Failed(AgentLinkError),
}

/// The Hub-first resolver. Cheap to clone; it shares its transport.
#[derive(Clone)]
pub struct AgentLinkResolver {
    transport: Arc<dyn GatewayTransport>,
}

impl std::fmt::Debug for AgentLinkResolver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentLinkResolver").finish_non_exhaustive()
    }
}

impl AgentLinkResolver {
    pub fn new(transport: Arc<dyn GatewayTransport>) -> Self {
        Self { transport }
    }

    /// Resolves `target` against Hub. Sends only passive `GET`s; see the module documentation.
    pub async fn resolve(&self, target: &AgentLinkTarget) -> AgentLinkResult {
        let task_id = match target.task_id {
            Some(task_id) => task_id,
            None => match self.find_task(target).await? {
                Ok(task_id) => task_id,
                Err(disposition) => return Ok(disposition),
            },
        };
        self.resolve_task(task_id, target).await
    }

    async fn resolve_task(&self, task_id: i64, target: &AgentLinkTarget) -> AgentLinkResult {
        let detail_json = match self
            .get(GatewayRequest::get(format!("/tasks/{task_id}")).at_root())
            .await
        {
            Ok(json) => json,
            Err(refusal) => return refusal.settle(Some(task_id)),
        };
        let detail = try_decode_task_detail(&detail_json).map_err(|detail| invalid(&detail))?;
        let archived = detail_json["data"]
            .get("archived_at")
            .is_some_and(|at| !at.is_null());
        let agents = match self.agents(task_id).await {
            Ok(agents) => agents,
            Err(refusal) => return refusal.after_task().settle(Some(task_id)),
        };
        let owner = owning_agent(&agents, target);
        let live = live_link(&detail, &agents, owner, target, archived);
        match live {
            Ok(link) => Ok(AgentLinkDisposition::Live(link)),
            Err(reason) => {
                self.history(task_id, owner.map(|agent| agent.agent.id), target, reason)
                    .await
            }
        }
    }

    /// The history of the link, after Hub ruled out a live conversation.
    async fn history(
        &self,
        task_id: i64,
        agent_id: Option<i64>,
        target: &AgentLinkTarget,
        reason: HistoryReason,
    ) -> AgentLinkResult {
        let mut attempts = Vec::new();
        let mut archived = false;
        let mut cursor: Option<String> = None;
        for _ in 0..HISTORY_MAX_PAGES {
            let mut request = GatewayRequest::get(format!("/tasks/{task_id}/history")).at_root();
            if let Some(attempt) = target.attempt_id {
                request = request.with_query("attempt", attempt.to_string());
            } else {
                request = request.with_query("limit", HISTORY_PAGE_LIMIT.to_string());
                if let Some(cursor) = &cursor {
                    request = request.with_query("cursor", cursor.clone());
                }
            }
            let json = match self.get(request).await {
                Ok(json) => json,
                Err(Refusal::Refused(RevokedReason::TaskNotFound, _))
                    if target.attempt_id.is_some() =>
                {
                    // `404 not_found` for an attempt of another task: nothing of this task shows.
                    break;
                }
                Err(refusal) => return refusal.after_task().settle(Some(task_id)),
            };
            let page: HistoryPage = serde_json::from_value(json)
                .map_err(|error| invalid(&format!("task:history: {error}")))?;
            archived |= page.data.archived_at.is_some();
            attempts.extend(page.data.attempts);
            cursor = page.meta.and_then(|meta| meta.next_cursor);
            if target.attempt_id.is_some() || cursor.is_none() {
                break;
            }
        }
        let on_thread = |attempt: &HistoryAttempt| {
            attempt.conn.as_ref().is_some_and(|conn| {
                conn.environment_id == target.environment_id && conn.thread_id == target.thread_id
            })
        };
        // The agent of the link: the one Hub matched, else the one whose attempt ran the thread.
        let agent_id = agent_id.or_else(|| {
            attempts
                .iter()
                .rev()
                .find(|attempt| on_thread(attempt))
                .map(|attempt| attempt.agent_id)
        });
        let linked = attempts
            .iter()
            .rev()
            .find(|attempt| match target.attempt_id {
                Some(id) => attempt.id == id && agent_id.is_none_or(|a| attempt.agent_id == a),
                None => on_thread(attempt),
            })
            .map(|attempt| attempt.id);
        let mut own: Vec<AgentHistoryAttempt> = attempts
            .into_iter()
            .filter(|attempt| agent_id.is_some_and(|a| attempt.agent_id == a))
            .map(|attempt| AgentHistoryAttempt {
                attempt_id: attempt.id,
                agent_id: attempt.agent_id,
                subtask_id: attempt.subtask_id,
                conversation: attempt.conn,
                state: if archived {
                    AgentHistoryState::Archived
                } else {
                    AgentHistoryState::of(attempt.history.status.as_deref())
                },
                reason: attempt.history.reason,
            })
            .collect();
        own.sort_by_key(|attempt| attempt.attempt_id);
        let state = match linked.and_then(|id| own.iter().find(|a| a.attempt_id == id)) {
            Some(attempt) => attempt.state,
            None if archived => AgentHistoryState::Archived,
            None => AgentHistoryState::Unavailable,
        };
        Ok(AgentLinkDisposition::History(AgentLinkHistory {
            task_id,
            agent_id,
            attempt_id: linked,
            conversation: ConversationRef {
                environment_id: target.environment_id.clone(),
                thread_id: target.thread_id.clone(),
            },
            reason,
            state,
            attempts: own,
        }))
    }

    /// `GET /api/v1/tasks/{task}/agents`, with each agent's conversations.
    async fn agents(&self, task_id: i64) -> Result<Vec<HubAgent>, Refusal> {
        let json = self
            .get(GatewayRequest::get(format!("/tasks/{task_id}/agents")).at_root())
            .await?;
        let rows = json
            .get("data")
            .unwrap_or(&json)
            .as_array()
            .ok_or_else(|| Refusal::Failed(invalid("task:agent:list: data is not a list")))?;
        Ok(rows.iter().filter_map(HubAgent::decode).collect())
    }

    /// The task of a bare thread link, only from Hub's records: the environment's Instance in
    /// the fleet, then the task holding that Instance. Never guessed from the thread ID.
    async fn find_task(
        &self,
        target: &AgentLinkTarget,
    ) -> Result<Result<i64, AgentLinkDisposition>, AgentLinkError> {
        let client = OrbitTasksClient::new(Arc::clone(&self.transport));
        let environments = match client.environments().await {
            Ok(environments) => environments,
            Err(error) => return tasks_failure(error),
        };
        let Some(environment) = environments
            .iter()
            .find(|environment| environment.environment_id == target.environment_id)
        else {
            return Ok(Err(AgentLinkDisposition::NotTaskAgent(
                NotTaskAgent::EnvironmentNotListed,
            )));
        };
        let Some(instance_id) = environment.instance_id else {
            return Ok(Err(AgentLinkDisposition::NotTaskAgent(
                NotTaskAgent::NotAnInstance,
            )));
        };
        let query = TasksListQuery {
            project: environment.project_id,
            ..TasksListQuery::default()
        };
        let page = match client.list_all_tasks(&query, TASK_LIST_MAX_PAGES).await {
            Ok(page) => page,
            Err(error) => return tasks_failure(error),
        };
        let mut candidates: Vec<i64> = page
            .tasks
            .iter()
            .filter(|task| {
                task.instance_id
                    .or_else(|| task.workspace.as_ref().map(|w| w.instance_id))
                    == Some(instance_id)
            })
            .map(|task| task.id)
            .collect();
        candidates.sort_unstable_by(|a, b| b.cmp(a));
        let Some(&newest) = candidates.first() else {
            return Ok(Err(AgentLinkDisposition::NotTaskAgent(
                NotTaskAgent::NoTask,
            )));
        };
        if candidates.len() > 1 {
            // Several tasks held the Instance: the one whose agent ran the thread owns the link.
            for &task_id in &candidates {
                match self.agents(task_id).await {
                    Ok(agents) if owning_agent(&agents, target).is_some() => {
                        return Ok(Ok(task_id));
                    }
                    Ok(_) | Err(Refusal::Refused(RevokedReason::TaskNotFound, _)) => {}
                    Err(refusal) => return refusal.settle(None).map(Err),
                }
            }
        }
        // A thread on a task's Instance stays behind that task's Hub check, owned or not.
        Ok(Ok(newest))
    }

    async fn get(&self, request: GatewayRequest) -> Result<Value, Refusal> {
        // The transport's own message can name the URL; the fixed text names nothing.
        let response = self.transport.send(request).await.map_err(|_| {
            Refusal::Failed(AgentLinkError {
                reason: AgentLinkErrorReason::Unreachable,
                message: "The Orbit Gateway did not answer.".to_owned(),
            })
        })?;
        let json = serde_json::from_str::<Value>(&response.body).unwrap_or(Value::Null);
        if (200..300).contains(&response.status) {
            return Ok(json);
        }
        let envelope = decode_error_envelope(&json);
        let message = envelope.as_ref().map_or_else(
            || format!("The Orbit Gateway answered {}.", response.status),
            |(_, message)| message.clone(),
        );
        let code = envelope.as_ref().map(|(code, _)| code.as_str());
        let reason = match (response.status, code) {
            (401, _) => RevokedReason::Unauthenticated,
            (403, Some("peer.identity_unknown")) => RevokedReason::NotANode,
            (403, Some("node_access.required")) => RevokedReason::AccessRequired,
            (403, _) => RevokedReason::Denied,
            (404, Some("http.404" | "not_found")) => RevokedReason::TaskNotFound,
            _ => {
                return Err(Refusal::Failed(AgentLinkError {
                    reason: AgentLinkErrorReason::Gateway,
                    message,
                }));
            }
        };
        Err(Refusal::Refused(reason, message))
    }
}

impl Refusal {
    /// A refusal of a read below a task `task:show` just found. A 404 there cannot mean the task
    /// is gone: the Gateway answers `404 not_found` for any path no route serves, such as
    /// `task:history` on a Gateway older than that route. It fails closed instead of revoking.
    fn after_task(self) -> Self {
        match self {
            Self::Refused(RevokedReason::TaskNotFound, message) => Self::Failed(AgentLinkError {
                reason: AgentLinkErrorReason::Gateway,
                message: format!("The Orbit Gateway does not serve this task read ({message})."),
            }),
            other => other,
        }
    }

    /// A refusal revokes the link; a failure stays an error and never implies revoked.
    fn settle(self, task_id: Option<i64>) -> AgentLinkResult {
        match self {
            Self::Refused(reason, message) => Ok(revoked(task_id, reason, message)),
            Self::Failed(error) => Err(error),
        }
    }
}

fn revoked(task_id: Option<i64>, reason: RevokedReason, message: String) -> AgentLinkDisposition {
    AgentLinkDisposition::Revoked(AgentLinkRevoked {
        task_id,
        reason,
        message,
    })
}

fn invalid(detail: &str) -> AgentLinkError {
    AgentLinkError {
        reason: AgentLinkErrorReason::InvalidResponse,
        message: format!("The Orbit Gateway sent an unexpected task response ({detail})."),
    }
}

/// A failed fleet or task list read: Hub's explicit refusals revoke, anything else fails closed.
fn tasks_failure<T>(error: TasksError) -> Result<Result<T, AgentLinkDisposition>, AgentLinkError> {
    let refused = |reason| Ok(Err(revoked(None, reason, error.message.clone())));
    match error.reason {
        TasksErrorReason::NotANode => refused(RevokedReason::NotANode),
        TasksErrorReason::AccessRequired => refused(RevokedReason::AccessRequired),
        TasksErrorReason::InvalidResponse => Err(AgentLinkError {
            reason: AgentLinkErrorReason::InvalidResponse,
            message: error.message,
        }),
        TasksErrorReason::NotFound
        | TasksErrorReason::ExtensionDisabled
        | TasksErrorReason::Unreachable => Err(AgentLinkError {
            reason: AgentLinkErrorReason::Unreachable,
            message: error.message,
        }),
    }
}

/// One `task:agent:list` row: the agent and every conversation it ran in.
#[derive(Debug, Clone)]
struct HubAgent {
    agent: TaskAgent,
    conversations: Vec<ConversationRef>,
}

impl HubAgent {
    fn decode(row: &Value) -> Option<Self> {
        let agent: TaskAgent = serde_json::from_value(row.clone()).ok()?;
        let mut conversations: Vec<ConversationRef> = row
            .get("conversations")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|c| serde_json::from_value(c.get("conn")?.clone()).ok())
            .collect();
        if let Some(conn) = &agent.conn
            && !conversations.contains(conn)
        {
            conversations.push(conn.clone());
        }
        Some(Self {
            agent,
            conversations,
        })
    }

    /// Whether the agent ran `thread_id` (on any environment).
    fn ran(&self, thread_id: &str) -> bool {
        self.conversations.iter().any(|c| c.thread_id == thread_id)
    }
}

/// The agent Hub records as running the link's thread, honouring an agent the link names.
fn owning_agent<'a>(agents: &'a [HubAgent], target: &AgentLinkTarget) -> Option<&'a HubAgent> {
    agents.iter().find(|agent| {
        target.agent_id.is_none_or(|id| agent.agent.id == id) && agent.ran(&target.thread_id)
    })
}

/// A live link, or why the link opens history. Every condition comes from the fresh Hub reads.
fn live_link(
    detail: &TaskDetail,
    agents: &[HubAgent],
    owner: Option<&HubAgent>,
    target: &AgentLinkTarget,
    archived: bool,
) -> Result<LiveAgentLink, HistoryReason> {
    let summary = &detail.summary;
    let environment = summary.environment();
    let hub = summary.hub.as_ref();
    let reason = match environment {
        TaskEnvironment::Disposed => Some(HistoryReason::Gone),
        TaskEnvironment::Stopped => Some(HistoryReason::Asleep),
        _ if archived || summary.lane() == TaskLane::Done => Some(HistoryReason::Ended),
        TaskEnvironment::NotStarted => Some(HistoryReason::NotReady),
        _ if !hub.is_some_and(HubTaskState::is_station_ready) => Some(HistoryReason::NotReady),
        _ => None,
    };
    if let Some(reason) = reason {
        return Err(reason);
    }
    // Hub reports a usable Station only when every task agent's conversation is on the task's
    // environment, so the agents' environment is the one Hub verified for this caller.
    let mut environments = agents
        .iter()
        .filter_map(|agent| agent.agent.conn.as_ref())
        .map(|conn| conn.environment_id.as_str());
    let verified = environments.next();
    let consistent = verified.is_some() && environments.all(|env| Some(env) == verified);
    let inventory_matches = match &environment {
        TaskEnvironment::Ready { environment_id } => *environment_id == target.environment_id,
        _ => true,
    };
    let Some(owner) = owner else {
        return Err(HistoryReason::Mismatch);
    };
    let conversation = ConversationRef {
        environment_id: target.environment_id.clone(),
        thread_id: target.thread_id.clone(),
    };
    if !consistent
        || verified != Some(target.environment_id.as_str())
        || !inventory_matches
        || !owner.conversations.contains(&conversation)
    {
        return Err(HistoryReason::Mismatch);
    }
    Ok(LiveAgentLink {
        task_id: summary.id,
        agent_id: owner.agent.id,
        conversation,
    })
}

#[derive(Deserialize)]
struct HistoryPage {
    data: HistoryData,
    #[serde(default)]
    meta: Option<HistoryMeta>,
}

#[derive(Deserialize)]
struct HistoryMeta {
    #[serde(default)]
    next_cursor: Option<String>,
}

#[derive(Deserialize)]
struct HistoryData {
    #[serde(default)]
    archived_at: Option<Value>,
    #[serde(default)]
    attempts: Vec<HistoryAttempt>,
}

#[derive(Deserialize)]
struct HistoryAttempt {
    id: i64,
    agent_id: i64,
    #[serde(default)]
    subtask_id: Option<i64>,
    #[serde(default, deserialize_with = "lenient_conn")]
    conn: Option<ConversationRef>,
    #[serde(default)]
    history: HistoryExport,
}

#[derive(Default, Deserialize)]
struct HistoryExport {
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    reason: Option<String>,
}

fn lenient_conn<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<ConversationRef>, D::Error> {
    let value = Option::<Value>::deserialize(deserializer)?;
    Ok(value.and_then(|value| serde_json::from_value(value).ok()))
}

#[cfg(test)]
mod tests;
