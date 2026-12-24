//! The Hub-first task-agent link resolver, shared by Conn Desktop and Conn for iPhone.
//!
//! A task-agent link names a task and an agent or conversation of it. Before a client opens a
//! Station session, wakes an Instance, or reads a cached environment, it asks Hub where that
//! link stands, and Hub alone answers:
//!
//! - [`AgentLinkDisposition::Live`]: a fresh `GET /tasks/{task}` confirmed the task's Instance is
//!   awake, set up and serves a usable Station ([`HubTaskState::is_station_ready`]). That Station is
//!   also the environment the link's conversation lives on, and Hub records the conversation as
//!   one of this task's agents.
//! - [`AgentLinkDisposition::History`]: the Instance is asleep, gone, not ready, or the link names
//!   a conversation on an environment the task no longer runs. The link opens the history Hub
//!   kept (`GET /tasks/{task}/history`) with its `available`, `incomplete`, `unavailable` or
//!   `archived` state.
//! - [`AgentLinkDisposition::Revoked`]: Hub refused the caller with 401 or 403.
//!
//! Anything else is an [`AgentLinkError`]: the Gateway did not answer, answered off-contract, or
//! does not know the task or conversation. An error never stands for revocation, and never falls
//! back to a wake, a cached environment or the Station.
//!
//! The resolver is passive. It sends only the `GET` reads above and the inventory read
//! `GET /instances` that confirms the task's environment ([`OrbitTasksClient::get_task`] makes
//! the same one). It never calls `POST /instances/{id}/wake` and never requests a Station
//! session. Error messages name only Hub's error message or the status, never a request header
//! or token.

use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;

use crate::client::OrbitTasksClient;
use crate::gateway::{GatewayRequest, GatewayTransport};
use crate::tasks::{
    AgentRole, AgentState, ConversationRef, HubTaskState, TaskDetail, TaskEnvironment,
    decode_error_envelope, try_decode_task_detail,
};

/// History pages the resolver reads to find an attempt the link does not name by ID.
const MAX_HISTORY_PAGES: usize = 10;
/// Attempts per history page, Hub's maximum.
const HISTORY_PAGE_LIMIT: &str = "20";

/// What a task-agent link names. `task_id` is always known: a link without it must first find its
/// task through verified Hub metadata, never by guessing from a thread ID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentLinkTarget {
    pub task_id: i64,
    /// Orbit's agent record ID ([`crate::tasks::TaskAgent::id`]), never a Conn thread ID.
    pub agent_id: Option<i64>,
    /// Hub's attempt ID (`attempts[].id` of `task:history`), when the link names one attempt.
    pub attempt_id: Option<i64>,
    /// The Conn conversation the link opens, as Hub records it.
    pub conversation: Option<ConversationRef>,
}

impl AgentLinkTarget {
    /// A link to the current conversation of one of the task's agents.
    #[must_use]
    pub fn agent(task_id: i64, agent_id: i64) -> Self {
        Self {
            task_id,
            agent_id: Some(agent_id),
            attempt_id: None,
            conversation: None,
        }
    }

    /// A link to one conversation of the task.
    #[must_use]
    pub fn conversation(
        task_id: i64,
        environment_id: impl Into<String>,
        thread_id: impl Into<String>,
    ) -> Self {
        Self {
            task_id,
            agent_id: None,
            attempt_id: None,
            conversation: Some(ConversationRef {
                environment_id: environment_id.into(),
                thread_id: thread_id.into(),
            }),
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

/// Where a task-agent link stands, by Hub.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentLinkDisposition {
    /// Open the conversation on its Station: Hub confirmed it awake, ready and usable just now.
    Live(LiveAgentLink),
    /// Open the history Hub kept. Never wake the Instance or contact its Station for it.
    History(AgentLinkHistory),
    /// Hub refused this caller. Clear what the link showed.
    Revoked(AgentLinkRevocation),
}

/// A conversation Hub confirmed reachable on the task's own usable Station.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveAgentLink {
    pub task_id: i64,
    /// The agent whose conversation this is. `None` for a child thread Hub knows only by its
    /// attempt.
    pub agent_id: Option<i64>,
    pub role: Option<AgentRole>,
    /// The task's Station, which is also the conversation's environment.
    pub environment_id: String,
    pub thread_id: String,
    /// Hub's state of the agent on this read, when the thread is that agent's current
    /// conversation. `None` for an earlier conversation, a child thread, or an agent Hub has not
    /// observed yet.
    pub state: Option<AgentState>,
}

impl LiveAgentLink {
    /// The agent waits on a person here: it asks for input or awaits approval.
    #[must_use]
    pub fn needs_attention(&self) -> bool {
        self.state.is_some_and(AgentState::needs_attention)
    }
}

/// Why the link opens history and not the Station.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AgentLinkHistoryReason {
    /// The task never started, so it has no Instance.
    NotStarted,
    /// The Instance is asleep.
    Asleep,
    /// The Instance was removed, or the task is done without one.
    Gone,
    /// Hub did not confirm the Instance awake, set up and serving a usable Station.
    NotReady,
    /// The conversation lives on an environment the task's Station no longer is.
    StaleEnvironment,
    /// The agent has no conversation Hub can link.
    NoConversation,
}

/// The availability of a kept conversation, as `task:history` reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AgentLinkHistoryState {
    /// The capture is complete (`complete`).
    Available,
    /// The capture is partial (`incomplete`); `reason` and `omitted` say what is missing.
    Incomplete,
    /// No export was stored (`unavailable`), or Hub sent a state this version does not name.
    Unavailable,
    /// `task:archive` deleted the task's history (`archived`).
    Archived,
}

impl AgentLinkHistoryState {
    fn parse(status: Option<&str>) -> Self {
        match status {
            Some("complete") => Self::Available,
            Some("incomplete") => Self::Incomplete,
            Some("archived") => Self::Archived,
            _ => Self::Unavailable,
        }
    }
}

/// The coordinates of the history a link opens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentLinkHistory {
    pub task_id: i64,
    pub reason: AgentLinkHistoryReason,
    pub agent_id: Option<i64>,
    /// The attempt that holds the conversation. `None` when Hub kept no attempt for it.
    pub attempt_id: Option<i64>,
    pub conversation: Option<ConversationRef>,
    pub state: AgentLinkHistoryState,
    /// Hub's `reason` for an incomplete capture.
    pub detail: Option<String>,
}

/// How Hub refused the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AgentLinkRevocationReason {
    /// 401: the caller is not authenticated.
    Unauthenticated,
    /// 403 `peer.identity_unknown`: this device is not an active Orbit Node.
    NotANode,
    /// 403 `node_access.required`: the access edge is missing or revoked.
    AccessRequired,
    /// Another 403.
    Forbidden,
}

/// Hub's refusal, with the message it sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentLinkRevocation {
    pub task_id: i64,
    pub reason: AgentLinkRevocationReason,
    pub message: String,
}

/// Why a link could not be resolved. None of these mean the link is revoked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AgentLinkErrorKind {
    /// No answer, a timeout, or a 5xx or other unexpected status. Try again later.
    Transport,
    /// Hub answered something this contract does not describe.
    InvalidResponse,
    /// Hub does not know the task, or the conversation or agent is not part of it.
    NotFound,
    /// 409 `extension.disabled`: the Tasks extension is off.
    Unavailable,
    /// The link names neither an agent nor a conversation, or names an agent and a conversation
    /// that do not belong together.
    InvalidTarget,
}

/// A link that could not be resolved, with the message to show.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{message}")]
pub struct AgentLinkError {
    pub kind: AgentLinkErrorKind,
    pub message: String,
}

impl AgentLinkError {
    fn new(kind: AgentLinkErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

pub type AgentLinkResult = Result<AgentLinkDisposition, AgentLinkError>;

/// A read that did not succeed: Hub refused the caller, or the read failed.
enum Failure {
    Revoked(AgentLinkRevocationReason, String),
    Error(AgentLinkError),
}

impl From<AgentLinkError> for Failure {
    fn from(error: AgentLinkError) -> Self {
        Self::Error(error)
    }
}

/// One agent of `GET /tasks/{task}/agents`.
#[derive(Debug, Clone, Deserialize)]
pub struct HubAgent {
    pub id: i64,
    pub role: Option<AgentRole>,
    pub scope: Option<String>,
    pub subtask_id: Option<i64>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub created_at: Option<String>,
    /// `None` before Hub's first observation.
    #[serde(default)]
    pub state: Option<AgentState>,
    /// The agent's current conversation.
    #[serde(default)]
    pub conn: Option<ConversationRef>,
    /// Every conversation the agent ran in, oldest first.
    #[serde(default, deserialize_with = "lenient_conversations")]
    conversations: Vec<ConversationRef>,
}

impl HubAgent {
    fn owns(&self, conversation: &ConversationRef) -> bool {
        self.conn.as_ref() == Some(conversation) || self.conversations.contains(conversation)
    }

    /// The agent's state, only for its current conversation.
    fn state_in(&self, conversation: &ConversationRef) -> Option<AgentState> {
        self.state
            .filter(|_| self.conn.as_ref() == Some(conversation))
    }
}

/// `conversations[].conn`, leaving out a row off the contract.
fn lenient_conversations<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Vec<ConversationRef>, D::Error> {
    let rows = Option::<Vec<Value>>::deserialize(deserializer)?.unwrap_or_default();
    Ok(rows
        .iter()
        .filter_map(|row| serde_json::from_value(row.get("conn")?.clone()).ok())
        .collect())
}

/// One attempt of `GET /tasks/{task}/history`, without its content.
#[derive(Debug, Clone)]
struct HubAttempt {
    id: i64,
    agent_id: Option<i64>,
    conn: Option<ConversationRef>,
    status: Option<String>,
    detail: Option<String>,
    children: Vec<(ConversationRef, Option<String>, Option<String>)>,
}

fn history_status(history: &Value) -> (Option<String>, Option<String>) {
    let text = |key: &str| history.get(key).and_then(Value::as_str).map(str::to_owned);
    (text("status"), text("reason"))
}

fn conversation_of(value: &Value) -> Option<ConversationRef> {
    serde_json::from_value(value.get("conn")?.clone()).ok()
}

fn decode_attempt(value: &Value) -> Option<HubAttempt> {
    let (status, detail) = history_status(value.get("history")?);
    Some(HubAttempt {
        id: value.get("id")?.as_i64()?,
        agent_id: value.get("agent_id").and_then(Value::as_i64),
        conn: conversation_of(value),
        status,
        detail,
        children: value
            .get("children")
            .and_then(Value::as_array)
            .map(|children| {
                children
                    .iter()
                    .filter_map(|child| {
                        let (status, detail) = history_status(child.get("history")?);
                        Some((conversation_of(child)?, status, detail))
                    })
                    .collect()
            })
            .unwrap_or_default(),
    })
}

/// One page of `task:history`: whether the task is archived, its attempts and the next cursor.
struct HistoryPage {
    archived: bool,
    attempts: Vec<HubAttempt>,
    next_cursor: Option<String>,
}

fn decode_history_page(json: &Value) -> Result<HistoryPage, String> {
    let data = json.get("data").ok_or("data: missing field")?;
    let attempts = data
        .get("attempts")
        .and_then(Value::as_array)
        .ok_or("data.attempts: not an array")?;
    Ok(HistoryPage {
        archived: data.get("archived_at").is_some_and(|at| !at.is_null()),
        attempts: attempts.iter().filter_map(decode_attempt).collect(),
        next_cursor: json
            .pointer("/meta/next_cursor")
            .and_then(Value::as_str)
            .map(str::to_owned),
    })
}

/// The kept conversation a link resolved to in history.
struct Kept {
    attempt_id: i64,
    agent_id: Option<i64>,
    conversation: Option<ConversationRef>,
    state: AgentLinkHistoryState,
    detail: Option<String>,
}

/// Resolves task-agent links against Hub. Cheap to clone.
#[derive(Clone)]
pub struct AgentLinkResolver {
    tasks: OrbitTasksClient,
}

impl std::fmt::Debug for AgentLinkResolver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentLinkResolver").finish_non_exhaustive()
    }
}

impl AgentLinkResolver {
    #[must_use]
    pub fn new(transport: Arc<dyn GatewayTransport>) -> Self {
        Self {
            tasks: OrbitTasksClient::new(transport),
        }
    }

    /// A resolver over the Tasks client's transport.
    #[must_use]
    pub fn for_tasks(tasks: &OrbitTasksClient) -> Self {
        Self::new(tasks.transport())
    }

    /// Asks Hub where `target` stands. Sends only passive `GET` reads: it never wakes an Instance
    /// and never contacts a Station.
    pub async fn resolve(&self, target: &AgentLinkTarget) -> AgentLinkResult {
        let task_id = target.task_id;
        if target.agent_id.is_none() && target.conversation.is_none() && target.attempt_id.is_none()
        {
            return Err(AgentLinkError::new(
                AgentLinkErrorKind::InvalidTarget,
                format!("The link to task {task_id} names no agent or conversation."),
            ));
        }
        match self.resolve_inner(target).await {
            Ok(disposition) => Ok(disposition),
            Err(Failure::Revoked(reason, message)) => {
                Ok(AgentLinkDisposition::Revoked(AgentLinkRevocation {
                    task_id,
                    reason,
                    message,
                }))
            }
            Err(Failure::Error(error)) => Err(error),
        }
    }

    async fn resolve_inner(
        &self,
        target: &AgentLinkTarget,
    ) -> Result<AgentLinkDisposition, Failure> {
        let task_id = target.task_id;
        let mut detail: TaskDetail = self
            .get(
                GatewayRequest::get(format!("/tasks/{task_id}")).at_root(),
                try_decode_task_detail,
            )
            .await?;
        // The same passive inventory read `get_task` makes. It supplies the environment only
        // when Hub confirmed awake, ready and usable on this very read.
        self.tasks
            .hydrate_workspaces(std::slice::from_mut(&mut detail.summary))
            .await;
        let agents = self.get(agents_request(task_id), decode_agents).await?;
        let agent = self.agent_of(target, &agents)?;

        let ready_env = match (&detail.summary.hub, detail.summary.environment()) {
            (Some(hub), TaskEnvironment::Ready { environment_id })
                if HubTaskState::is_station_ready(hub) =>
            {
                Some(environment_id)
            }
            _ => None,
        };
        let history_reason = match detail.summary.environment() {
            TaskEnvironment::NotStarted => AgentLinkHistoryReason::NotStarted,
            TaskEnvironment::Stopped => AgentLinkHistoryReason::Asleep,
            TaskEnvironment::Disposed => AgentLinkHistoryReason::Gone,
            TaskEnvironment::Unreachable | TaskEnvironment::Ready { .. } => {
                AgentLinkHistoryReason::NotReady
            }
        };

        // The conversation the link opens: the one it names, or the agent's current one.
        let named = target.conversation.clone();
        let conversation = named
            .clone()
            .or_else(|| agent.and_then(|agent| agent.conn.clone()));

        if let Some(environment_id) = ready_env {
            match &conversation {
                Some(conversation) if conversation.environment_id == environment_id => {
                    // Hub must vouch for the thread: an agent's conversation, or a child thread
                    // captured under one of the task's attempts.
                    let known = agents.iter().find(|agent| agent.owns(conversation));
                    if target.attempt_id.is_none()
                        && let Some(owner) = known.or(agent.filter(|a| a.owns(conversation)))
                    {
                        return Ok(AgentLinkDisposition::Live(LiveAgentLink {
                            task_id,
                            agent_id: Some(owner.id),
                            role: owner.role,
                            environment_id,
                            thread_id: conversation.thread_id.clone(),
                            state: owner.state_in(conversation),
                        }));
                    }
                    let kept = self.find_kept(target, agent, Some(conversation)).await?;
                    return match kept {
                        Some((_, kept)) => {
                            let owner = kept
                                .agent_id
                                .and_then(|id| agents.iter().find(|a| a.id == id));
                            Ok(AgentLinkDisposition::Live(LiveAgentLink {
                                task_id,
                                agent_id: kept.agent_id,
                                role: owner.and_then(|a| a.role),
                                environment_id,
                                thread_id: conversation.thread_id.clone(),
                                state: owner.and_then(|a| a.state_in(conversation)),
                            }))
                        }
                        None => Err(not_part_of(task_id).into()),
                    };
                }
                Some(_) => {
                    return self
                        .history(
                            target,
                            agent,
                            conversation.as_ref(),
                            AgentLinkHistoryReason::StaleEnvironment,
                        )
                        .await;
                }
                None => {
                    return self
                        .history(target, agent, None, AgentLinkHistoryReason::NoConversation)
                        .await;
                }
            }
        }
        self.history(target, agent, conversation.as_ref(), history_reason)
            .await
    }

    /// The agent the link names, checked against the conversation it names.
    fn agent_of<'a>(
        &self,
        target: &AgentLinkTarget,
        agents: &'a [HubAgent],
    ) -> Result<Option<&'a HubAgent>, Failure> {
        let task_id = target.task_id;
        let Some(agent_id) = target.agent_id else {
            return Ok(target
                .conversation
                .as_ref()
                .and_then(|conversation| agents.iter().find(|agent| agent.owns(conversation))));
        };
        let agent = agents
            .iter()
            .find(|agent| agent.id == agent_id)
            .ok_or_else(|| {
                AgentLinkError::new(
                    AgentLinkErrorKind::NotFound,
                    format!("Agent {agent_id} is not an agent of task {task_id}."),
                )
            })?;
        if let Some(conversation) = &target.conversation
            && let Some(owner) = agents.iter().find(|other| other.owns(conversation))
            && owner.id != agent_id
        {
            return Err(AgentLinkError::new(
                AgentLinkErrorKind::InvalidTarget,
                format!("The conversation belongs to another agent of task {task_id}."),
            )
            .into());
        }
        Ok(Some(agent))
    }

    /// History for the link, with the state Hub kept.
    async fn history(
        &self,
        target: &AgentLinkTarget,
        agent: Option<&HubAgent>,
        conversation: Option<&ConversationRef>,
        reason: AgentLinkHistoryReason,
    ) -> Result<AgentLinkDisposition, Failure> {
        let task_id = target.task_id;
        let found = self.find_kept(target, agent, conversation).await?;
        let history = match found {
            Some((archived, kept)) => AgentLinkHistory {
                task_id,
                reason,
                agent_id: kept.agent_id.or(agent.map(|a| a.id)),
                attempt_id: Some(kept.attempt_id),
                conversation: kept.conversation.or_else(|| conversation.cloned()),
                state: if archived {
                    AgentLinkHistoryState::Archived
                } else {
                    kept.state
                },
                detail: if archived { None } else { kept.detail },
            },
            None if agent.is_none() && target.attempt_id.is_none() => {
                // Hub knows the conversation neither as an agent's nor as a kept attempt.
                return Err(not_part_of(task_id).into());
            }
            None => AgentLinkHistory {
                task_id,
                reason,
                agent_id: agent.map(|a| a.id),
                attempt_id: None,
                conversation: conversation.cloned(),
                state: AgentLinkHistoryState::Unavailable,
                detail: None,
            },
        };
        Ok(AgentLinkDisposition::History(history))
    }

    /// The attempt (or child thread of one) that holds the link's conversation, and whether the
    /// task's history is archived. Reads the named attempt only, or pages through the attempts.
    async fn find_kept(
        &self,
        target: &AgentLinkTarget,
        agent: Option<&HubAgent>,
        conversation: Option<&ConversationRef>,
    ) -> Result<Option<(bool, Kept)>, Failure> {
        let task_id = target.task_id;
        let path = format!("/tasks/{task_id}/history");
        let matches = |attempt: &HubAttempt| -> Option<Kept> {
            if target.attempt_id.is_some_and(|id| id != attempt.id) {
                return None;
            }
            if let Some(agent_id) = target.agent_id
                && attempt.agent_id != Some(agent_id)
            {
                return None;
            }
            let kept =
                |conversation: Option<ConversationRef>, status: &Option<String>, detail| Kept {
                    attempt_id: attempt.id,
                    agent_id: attempt.agent_id,
                    conversation,
                    state: AgentLinkHistoryState::parse(status.as_deref()),
                    detail,
                };
            match conversation {
                Some(wanted) if attempt.conn.as_ref() == Some(wanted) => Some(kept(
                    attempt.conn.clone(),
                    &attempt.status,
                    attempt.detail.clone(),
                )),
                Some(wanted) => attempt
                    .children
                    .iter()
                    .find(|(child, ..)| child == wanted)
                    .map(|(child, status, detail)| {
                        kept(Some(child.clone()), status, detail.clone())
                    }),
                None if target.attempt_id.is_some()
                    || agent.is_some_and(|a| attempt.agent_id == Some(a.id)) =>
                {
                    Some(kept(
                        attempt.conn.clone(),
                        &attempt.status,
                        attempt.detail.clone(),
                    ))
                }
                None => None,
            }
        };
        if let Some(attempt_id) = target.attempt_id {
            let request = GatewayRequest::get(path)
                .at_root()
                .with_query("attempt", attempt_id.to_string());
            let page = match self.get(request, decode_history_page).await {
                Err(Failure::Error(error)) if error.kind == AgentLinkErrorKind::NotFound => {
                    return Ok(None);
                }
                page => page?,
            };
            return Ok(page
                .attempts
                .iter()
                .find_map(matches)
                .map(|kept| (page.archived, kept)));
        }
        let mut cursor: Option<String> = None;
        // With no conversation named, the latest attempt of the agent wins.
        let mut latest: Option<(bool, Kept)> = None;
        for _ in 0..MAX_HISTORY_PAGES {
            let mut request = GatewayRequest::get(path.clone())
                .at_root()
                .with_query("limit", HISTORY_PAGE_LIMIT);
            if let Some(cursor) = &cursor {
                request = request.with_query("cursor", cursor.clone());
            }
            let page = self.get(request, decode_history_page).await?;
            for kept in page.attempts.iter().filter_map(matches) {
                if conversation.is_some() {
                    return Ok(Some((page.archived, kept)));
                }
                if latest
                    .as_ref()
                    .is_none_or(|(_, best)| kept.attempt_id > best.attempt_id)
                {
                    latest = Some((page.archived, kept));
                }
            }
            match page.next_cursor {
                Some(next) if Some(&next) != cursor.as_ref() => cursor = Some(next),
                _ => break,
            }
        }
        Ok(latest)
    }

    /// One passive read, classified: 401 and 403 are Hub's refusal, everything else an error.
    async fn get<T>(
        &self,
        request: GatewayRequest,
        decode: impl FnOnce(&Value) -> Result<T, String>,
    ) -> Result<T, Failure> {
        debug_assert_eq!(
            request.method,
            crate::gateway::GatewayMethod::Get,
            "the resolver sends passive reads only"
        );
        let path = request.path.clone();
        let response = self
            .tasks
            .transport()
            .send(request)
            .await
            .map_err(|cause| {
                AgentLinkError::new(
                    AgentLinkErrorKind::Transport,
                    format!("The Orbit Gateway did not answer: {cause}"),
                )
            })?;
        let json = serde_json::from_str::<Value>(&response.body).unwrap_or(Value::Null);
        if !(200..300).contains(&response.status) {
            let envelope = decode_error_envelope(&json);
            let code = envelope.as_ref().map(|(code, _)| code.as_str());
            let message = envelope.as_ref().map_or_else(
                || format!("The Orbit Gateway answered {}.", response.status),
                |(_, message)| message.clone(),
            );
            let revoked = |reason| Err(Failure::Revoked(reason, message.clone()));
            return match (response.status, code) {
                (401, _) => revoked(AgentLinkRevocationReason::Unauthenticated),
                (403, Some("peer.identity_unknown")) => {
                    revoked(AgentLinkRevocationReason::NotANode)
                }
                (403, Some("node_access.required")) => {
                    revoked(AgentLinkRevocationReason::AccessRequired)
                }
                (403, _) => revoked(AgentLinkRevocationReason::Forbidden),
                (404, _) => Err(AgentLinkError::new(AgentLinkErrorKind::NotFound, message).into()),
                (409, Some("extension.disabled")) => {
                    Err(AgentLinkError::new(AgentLinkErrorKind::Unavailable, message).into())
                }
                _ => Err(AgentLinkError::new(AgentLinkErrorKind::Transport, message).into()),
            };
        }
        decode(&json).map_err(|detail| {
            AgentLinkError::new(
                AgentLinkErrorKind::InvalidResponse,
                format!("The Orbit Gateway sent an unexpected {path} response ({detail})."),
            )
            .into()
        })
    }
}

fn not_part_of(task_id: i64) -> AgentLinkError {
    AgentLinkError::new(
        AgentLinkErrorKind::NotFound,
        format!("Hub does not record this conversation for task {task_id}."),
    )
}

pub(crate) fn agents_request(task_id: i64) -> GatewayRequest {
    GatewayRequest::get(format!("/tasks/{task_id}/agents")).at_root()
}

/// Keep usable agents when another row is malformed. Only an empty array means no agents.
pub(crate) fn decode_agents(json: &Value) -> Result<Vec<HubAgent>, String> {
    let rows = json
        .get("data")
        .and_then(Value::as_array)
        .ok_or("data: not an array")?;
    let agents: Vec<_> = rows
        .iter()
        .filter_map(|row| HubAgent::deserialize(row).ok())
        .collect();
    if agents.is_empty() && !rows.is_empty() {
        return Err("invalid agent roster".to_owned());
    }
    Ok(agents)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use serde_json::json;

    use super::*;
    use crate::gateway::{BoxFuture, GatewayError, GatewayMethod, GatewayResponse};

    const ENV: &str = "env-81";
    const THREAD: &str = "thread-impl";

    /// Answers by path; records every request so tests can prove no wake or Station call.
    #[derive(Default)]
    struct Hub {
        routes: HashMap<String, (u16, Value)>,
        down: bool,
        seen: Mutex<Vec<GatewayRequest>>,
    }

    impl Hub {
        fn route(mut self, path: &str, status: u16, body: Value) -> Self {
            self.routes.insert(path.to_owned(), (status, body));
            self
        }

        fn seen(&self) -> Vec<GatewayRequest> {
            self.seen.lock().map(|s| s.clone()).unwrap_or_default()
        }

        /// No request woke an Instance, opened a Station session or wrote anything.
        fn assert_passive(&self) {
            for request in self.seen() {
                assert_eq!(request.method, GatewayMethod::Get, "{request:?}");
                assert!(request.root, "{request:?}");
                assert!(!request.path.contains("/wake"), "{request:?}");
                assert!(!request.path.contains("/session"), "{request:?}");
                assert!(!request.path.starts_with("/environments"), "{request:?}");
                assert!(
                    crate::gateway::checked_url(&request).is_ok(),
                    "not allowlisted: {request:?}"
                );
            }
        }
    }

    impl GatewayTransport for Hub {
        fn send(
            &self,
            request: GatewayRequest,
        ) -> BoxFuture<'_, Result<GatewayResponse, GatewayError>> {
            let answer = if self.down {
                Err(GatewayError::Network("ECONNREFUSED".to_owned()))
            } else {
                let (status, body) = self.routes.get(&request.path).cloned().unwrap_or((
                    500,
                    json!({"error": {"code": "unrouted", "message": "No route."}}),
                ));
                Ok(GatewayResponse {
                    status,
                    body: body.to_string(),
                })
            };
            if let Ok(mut seen) = self.seen.lock() {
                seen.push(request);
            }
            Box::pin(async move { answer })
        }
    }

    fn task(power: &str, setup: &str, station: &str) -> Value {
        json!({ "data": {
            "id": 42,
            "project": { "id": 7, "slug": "shop", "name": "shop" },
            "instance_id": 81,
            "title": "Example",
            "brief": "",
            "status": "running",
            "subtasks": [],
            "hub": { "power": power, "setup": setup, "station": station, "available_actions": [] }
        }})
    }

    fn instances(status: &str, power: &str, env: &str) -> Value {
        json!({ "data": [{
            "id": 81, "project_id": 7, "name": "task-42", "status": status, "power": power,
            "node": "beast", "conn": { "environment_id": env }
        }], "meta": {} })
    }

    fn conn(env: &str, thread: &str) -> Value {
        json!({ "environment_id": env, "thread_id": thread, "link": format!("orbit://thread/{env}/{thread}") })
    }

    fn agents() -> Value {
        agents_in("working")
    }

    fn agents_in(state: &str) -> Value {
        json!({ "data": [
            {
                "id": 5, "role": "implementer", "state": state, "conn": conn(ENV, THREAD),
                "conversations": [{ "conn": conn("env-old", "thread-round-1") }, { "conn": conn(ENV, THREAD) }]
            },
            { "id": 6, "role": "reviewer", "conn": null, "conversations": [] }
        ]})
    }

    fn history(archived: bool, attempts: Value) -> Value {
        json!({
            "data": {
                "task_id": 42,
                "archived_at": if archived { json!("2026-12-18T10:00:00Z") } else { Value::Null },
                "attempts": attempts,
            },
            "meta": { "next_cursor": null }
        })
    }

    fn attempt(id: i64, agent: i64, env: &str, thread: &str, status: &str) -> Value {
        json!({
            "id": id, "agent_id": agent, "role": "implementer", "subtask_id": null,
            "conn": conn(env, thread),
            "history": { "status": status, "reason": if status == "incomplete" { json!("timeout") } else { Value::Null } },
            "children": [{ "conn": conn(env, "child-1"), "history": { "status": "complete" } }]
        })
    }

    fn hub(task: Value, inventory: Value) -> Hub {
        Hub::default()
            .route("/tasks/42", 200, task)
            .route("/instances", 200, inventory)
            .route("/tasks/42/agents", 200, agents())
            .route(
                "/tasks/42/history",
                200,
                history(
                    false,
                    json!([
                        attempt(11, 5, "env-old", "thread-round-1", "complete"),
                        attempt(12, 5, ENV, THREAD, "incomplete")
                    ]),
                ),
            )
    }

    async fn resolve(hub: &Arc<Hub>, target: AgentLinkTarget) -> AgentLinkResult {
        AgentLinkResolver::new(hub.clone()).resolve(&target).await
    }

    #[tokio::test]
    async fn agent_links_live_requires_fresh_awake_ready_station() {
        let live = Arc::new(hub(
            task("awake", "ready", "usable"),
            instances("active", "awake", ENV),
        ));
        for target in [
            AgentLinkTarget::agent(42, 5),
            AgentLinkTarget::conversation(42, ENV, THREAD),
            AgentLinkTarget::conversation(42, ENV, THREAD).with_agent(5),
        ] {
            assert_eq!(
                resolve(&live, target).await,
                Ok(AgentLinkDisposition::Live(LiveAgentLink {
                    task_id: 42,
                    agent_id: Some(5),
                    role: Some(AgentRole::Implementer),
                    environment_id: ENV.to_owned(),
                    thread_id: THREAD.to_owned(),
                    state: Some(AgentState::Working),
                }))
            );
        }
        // A child thread Hub captured under an attempt is live on the same Station.
        let child = resolve(&live, AgentLinkTarget::conversation(42, ENV, "child-1")).await;
        assert!(
            matches!(&child, Ok(AgentLinkDisposition::Live(link)) if link.thread_id == "child-1" && link.agent_id == Some(5) && link.state.is_none()),
            "{child:?}"
        );
        live.assert_passive();
        assert!(live.seen().iter().any(|r| r.path == "/tasks/42"));

        // Every Hub fact must be confirmed: awake, ready and usable. Inventory alone never counts.
        for (power, setup, station) in [
            ("awake", "ready", "unknown"),
            ("awake", "ready", "unavailable"),
            ("awake", "not_ready", "usable"),
            ("unknown", "ready", "usable"),
        ] {
            let hub = Arc::new(hub(
                task(power, setup, station),
                instances("active", "awake", ENV),
            ));
            let got = resolve(&hub, AgentLinkTarget::agent(42, 5)).await;
            assert!(
                matches!(&got, Ok(AgentLinkDisposition::History(h)) if h.reason == AgentLinkHistoryReason::NotReady),
                "{power}/{setup}/{station}: {got:?}"
            );
            hub.assert_passive();
        }
        // A task row without Hub's block never opens live, whatever inventory says.
        let mut legacy = task("awake", "ready", "usable");
        legacy["data"].as_object_mut().unwrap().remove("hub");
        let hub = Arc::new(hub(legacy, instances("active", "awake", ENV)));
        let got = resolve(&hub, AgentLinkTarget::agent(42, 5)).await;
        assert!(
            matches!(got, Ok(AgentLinkDisposition::History(_))),
            "{got:?}"
        );

        // An agent without a linkable conversation opens history.
        let got = resolve(&live, AgentLinkTarget::agent(42, 6)).await;
        assert!(
            matches!(&got, Ok(AgentLinkDisposition::History(h)) if h.reason == AgentLinkHistoryReason::NoConversation && h.agent_id == Some(6)),
            "{got:?}"
        );
        // A link naming nothing is refused before any request.
        let empty = Arc::new(Hub::default());
        let target = AgentLinkTarget {
            task_id: 42,
            agent_id: None,
            attempt_id: None,
            conversation: None,
        };
        assert_eq!(
            resolve(&empty, target).await.map_err(|e| e.kind),
            Err(AgentLinkErrorKind::InvalidTarget)
        );
        assert!(empty.seen().is_empty());
    }

    #[tokio::test]
    async fn agent_links_live_carries_current_agent_state() {
        for (wire, state) in [
            (json!("asking_for_input"), Some(AgentState::AskingForInput)),
            (
                json!("awaiting_approval"),
                Some(AgentState::AwaitingApproval),
            ),
            (json!("failed"), Some(AgentState::Failed)),
            (json!("idle"), Some(AgentState::Idle)),
            (json!("dreaming"), Some(AgentState::Unknown)),
            (Value::Null, None),
        ] {
            let mut roster = agents_in("working");
            roster["data"][0]["state"] = wire.clone();
            let live = Arc::new(
                hub(
                    task("awake", "ready", "usable"),
                    instances("active", "awake", ENV),
                )
                .route("/tasks/42/agents", 200, roster),
            );
            for target in [
                AgentLinkTarget::agent(42, 5),
                AgentLinkTarget::conversation(42, ENV, THREAD),
            ] {
                let got = resolve(&live, target).await;
                let Ok(AgentLinkDisposition::Live(link)) = &got else {
                    panic!("{wire}: {got:?}");
                };
                assert_eq!(link.state, state, "{wire}");
                assert_eq!(
                    link.needs_attention(),
                    state.is_some_and(AgentState::needs_attention),
                    "{wire}"
                );
            }
            // An agent's earlier conversation never borrows its current state.
            let child = resolve(&live, AgentLinkTarget::conversation(42, ENV, "child-1")).await;
            assert!(
                matches!(&child, Ok(AgentLinkDisposition::Live(link)) if link.state.is_none()),
                "{wire}: {child:?}"
            );
            live.assert_passive();
        }

        // An agent awaiting approval on a sleeping Instance still opens history, without a wake.
        let asleep = Arc::new(
            hub(
                task("asleep", "ready", "unavailable"),
                instances("active", "asleep", ENV),
            )
            .route("/tasks/42/agents", 200, agents_in("awaiting_approval")),
        );
        let got = resolve(&asleep, AgentLinkTarget::agent(42, 5)).await;
        assert!(
            matches!(&got, Ok(AgentLinkDisposition::History(h)) if h.reason == AgentLinkHistoryReason::Asleep),
            "{got:?}"
        );
        asleep.assert_passive();

        // Nor does it on a Station Hub did not confirm usable.
        let not_ready = Arc::new(
            hub(
                task("awake", "ready", "unavailable"),
                instances("active", "awake", ENV),
            )
            .route("/tasks/42/agents", 200, agents_in("asking_for_input")),
        );
        let got = resolve(&not_ready, AgentLinkTarget::agent(42, 5)).await;
        assert!(
            matches!(&got, Ok(AgentLinkDisposition::History(h)) if h.reason == AgentLinkHistoryReason::NotReady),
            "{got:?}"
        );
        not_ready.assert_passive();

        // A refused agents read is a refusal, whatever state the agent was in.
        let refused = Arc::new(
            hub(
                task("awake", "ready", "usable"),
                instances("active", "awake", ENV),
            )
            .route(
                "/tasks/42/agents",
                403,
                json!({ "error": { "code": "node_access.required", "message": "Refused." } }),
            ),
        );
        let got = resolve(&refused, AgentLinkTarget::agent(42, 5)).await;
        assert!(
            matches!(&got, Ok(AgentLinkDisposition::Revoked(r)) if r.reason == AgentLinkRevocationReason::AccessRequired),
            "{got:?}"
        );
        refused.assert_passive();
    }

    #[tokio::test]
    async fn agent_links_sleeping_returns_history_without_wake() {
        let asleep = Arc::new(hub(
            task("asleep", "ready", "unavailable"),
            instances("active", "asleep", ENV),
        ));
        let got = resolve(&asleep, AgentLinkTarget::agent(42, 5)).await;
        assert_eq!(
            got,
            Ok(AgentLinkDisposition::History(AgentLinkHistory {
                task_id: 42,
                reason: AgentLinkHistoryReason::Asleep,
                agent_id: Some(5),
                attempt_id: Some(12),
                conversation: Some(ConversationRef {
                    environment_id: ENV.to_owned(),
                    thread_id: THREAD.to_owned()
                }),
                state: AgentLinkHistoryState::Incomplete,
                detail: Some("timeout".to_owned()),
            }))
        );
        let got = resolve(&asleep, AgentLinkTarget::conversation(42, ENV, THREAD)).await;
        assert!(
            matches!(&got, Ok(AgentLinkDisposition::History(h)) if h.reason == AgentLinkHistoryReason::Asleep && h.attempt_id == Some(12)),
            "{got:?}"
        );
        asleep.assert_passive();
        assert!(!asleep.seen().iter().any(|r| r.path.contains("wake")));
    }

    #[tokio::test]
    async fn agent_links_deleted_returns_history_states() {
        let mut removed = task("unknown", "not_ready", "unavailable");
        removed["data"]["status"] = json!("completed");
        removed["data"]["instance_id"] = Value::Null;
        let base = || hub(removed.clone(), json!({ "data": [], "meta": {} }));

        // Each stored state reads through; `complete` is available.
        for (status, state) in [
            ("complete", AgentLinkHistoryState::Available),
            ("incomplete", AgentLinkHistoryState::Incomplete),
            ("unavailable", AgentLinkHistoryState::Unavailable),
            ("future_state", AgentLinkHistoryState::Unavailable),
        ] {
            let hub = Arc::new(base().route(
                "/tasks/42/history",
                200,
                history(false, json!([attempt(12, 5, ENV, THREAD, status)])),
            ));
            let got = resolve(&hub, AgentLinkTarget::agent(42, 5).with_attempt(12)).await;
            assert!(
                matches!(&got, Ok(AgentLinkDisposition::History(h)) if h.reason == AgentLinkHistoryReason::Gone && h.state == state && h.attempt_id == Some(12)),
                "{status}: {got:?}"
            );
            hub.assert_passive();
            assert!(
                hub.seen()
                    .iter()
                    .any(|r| r.query.get("attempt").map(String::as_str) == Some("12"))
            );
        }
        // Archived history is archived whatever is stored.
        let archived = Arc::new(base().route(
            "/tasks/42/history",
            200,
            history(true, json!([attempt(12, 5, ENV, THREAD, "archived")])),
        ));
        let got = resolve(&archived, AgentLinkTarget::conversation(42, ENV, THREAD)).await;
        assert!(
            matches!(&got, Ok(AgentLinkDisposition::History(h)) if h.state == AgentLinkHistoryState::Archived && h.detail.is_none()),
            "{got:?}"
        );
        // A child thread keeps its own state.
        let got = resolve(&archived, AgentLinkTarget::conversation(42, ENV, "child-1")).await;
        assert!(
            matches!(&got, Ok(AgentLinkDisposition::History(h)) if h.state == AgentLinkHistoryState::Archived),
            "{got:?}"
        );
        // An agent Hub kept no attempt for is unavailable, not an error.
        let none = Arc::new(base().route("/tasks/42/history", 200, history(false, json!([]))));
        let got = resolve(&none, AgentLinkTarget::agent(42, 5)).await;
        assert!(
            matches!(&got, Ok(AgentLinkDisposition::History(h)) if h.attempt_id.is_none() && h.state == AgentLinkHistoryState::Unavailable),
            "{got:?}"
        );
        // A conversation Hub records nowhere for this task is not found.
        let got = resolve(&none, AgentLinkTarget::conversation(42, ENV, "foreign")).await;
        assert_eq!(got.map_err(|e| e.kind), Err(AgentLinkErrorKind::NotFound));
        // A removing Instance is gone too.
        let mut removing = task("awake", "not_ready", "unavailable");
        removing["data"]["status"] = json!("running");
        let hub = Arc::new(hub(removing, instances("destroying", "awake", ENV)));
        let got = resolve(&hub, AgentLinkTarget::agent(42, 5)).await;
        assert!(
            matches!(&got, Ok(AgentLinkDisposition::History(h)) if h.reason == AgentLinkHistoryReason::Gone),
            "{got:?}"
        );
        none.assert_passive();
        hub.assert_passive();
    }

    #[tokio::test]
    async fn agent_links_revoked_fails_closed() {
        for (status, code, reason) in [
            (
                401,
                "auth.required",
                AgentLinkRevocationReason::Unauthenticated,
            ),
            (
                403,
                "peer.identity_unknown",
                AgentLinkRevocationReason::NotANode,
            ),
            (
                403,
                "node_access.required",
                AgentLinkRevocationReason::AccessRequired,
            ),
            (403, "other.denied", AgentLinkRevocationReason::Forbidden),
        ] {
            let refusal = json!({ "error": { "code": code, "message": "Refused." } });
            let hub = Arc::new(Hub::default().route("/tasks/42", status, refusal.clone()));
            let got = resolve(&hub, AgentLinkTarget::agent(42, 5)).await;
            assert_eq!(
                got,
                Ok(AgentLinkDisposition::Revoked(AgentLinkRevocation {
                    task_id: 42,
                    reason,
                    message: "Refused.".to_owned(),
                }))
            );
            // Nothing follows the refusal.
            assert_eq!(hub.seen().len(), 1);
            hub.assert_passive();

            // A history read Hub refuses is a refusal too.
            let asleep = Arc::new(hub_with(task("asleep", "ready", "unavailable")).route(
                "/tasks/42/history",
                status,
                refusal,
            ));
            let got = resolve(&asleep, AgentLinkTarget::agent(42, 5)).await;
            assert!(matches!(got, Ok(AgentLinkDisposition::Revoked(r)) if r.reason == reason));
            asleep.assert_passive();
        }
    }

    fn hub_with(task: Value) -> Hub {
        hub(task, instances("active", "asleep", ENV))
    }

    #[tokio::test]
    async fn agent_links_transport_error_does_not_imply_revoked() {
        let down = Arc::new(Hub {
            down: true,
            ..Hub::default()
        });
        let got = resolve(&down, AgentLinkTarget::agent(42, 5)).await;
        assert_eq!(
            got.as_ref().map_err(|e| e.kind),
            Err(AgentLinkErrorKind::Transport)
        );
        assert!(got.unwrap_err().message.contains("did not answer"));
        assert_eq!(down.seen().len(), 1);
        down.assert_passive();

        for (status, body, kind) in [
            (500, json!({}), AgentLinkErrorKind::Transport),
            (502, json!("bad gateway"), AgentLinkErrorKind::Transport),
            (
                404,
                json!({ "error": { "code": "not_found", "message": "No task." } }),
                AgentLinkErrorKind::NotFound,
            ),
            (
                409,
                json!({ "error": { "code": "extension.disabled", "message": "Off." } }),
                AgentLinkErrorKind::Unavailable,
            ),
            (
                200,
                json!({ "nope": true }),
                AgentLinkErrorKind::InvalidResponse,
            ),
        ] {
            let hub = Arc::new(Hub::default().route("/tasks/42", status, body));
            let got = resolve(&hub, AgentLinkTarget::agent(42, 5)).await;
            assert_eq!(got.map_err(|e| e.kind), Err(kind), "{status}");
            hub.assert_passive();
        }
        // A failure after the task read fails closed too: no live fallback, no history guess.
        let agents_down = Arc::new(
            hub(
                task("awake", "ready", "usable"),
                instances("active", "awake", ENV),
            )
            .route("/tasks/42/agents", 503, json!({})),
        );
        let got = resolve(&agents_down, AgentLinkTarget::agent(42, 5)).await;
        assert_eq!(got.map_err(|e| e.kind), Err(AgentLinkErrorKind::Transport));
        let history_down = Arc::new(hub_with(task("asleep", "ready", "unavailable")).route(
            "/tasks/42/history",
            504,
            json!({}),
        ));
        let got = resolve(&history_down, AgentLinkTarget::agent(42, 5)).await;
        assert_eq!(got.map_err(|e| e.kind), Err(AgentLinkErrorKind::Transport));
        agents_down.assert_passive();
        history_down.assert_passive();
    }

    #[tokio::test]
    async fn agent_links_stale_environment_mismatch_does_not_open_live() {
        let live = || {
            hub(
                task("awake", "ready", "usable"),
                instances("active", "awake", ENV),
            )
        };
        // A conversation of an earlier round, on an environment the task no longer runs.
        let hub = Arc::new(live());
        let got = resolve(
            &hub,
            AgentLinkTarget::conversation(42, "env-old", "thread-round-1"),
        )
        .await;
        assert!(
            matches!(&got, Ok(AgentLinkDisposition::History(h))
                if h.reason == AgentLinkHistoryReason::StaleEnvironment
                    && h.attempt_id == Some(11)
                    && h.state == AgentLinkHistoryState::Available),
            "{got:?}"
        );
        // Inventory names another environment than the agent's: Hub's agent record is stale.
        let moved = Arc::new(hub_moved());
        let got = resolve(&moved, AgentLinkTarget::agent(42, 5)).await;
        assert!(
            matches!(&got, Ok(AgentLinkDisposition::History(h)) if h.reason == AgentLinkHistoryReason::StaleEnvironment),
            "{got:?}"
        );
        // A thread Hub does not record for the task never opens live, even on the right Station.
        let got = resolve(
            &hub,
            AgentLinkTarget::conversation(42, ENV, "guessed-thread"),
        )
        .await;
        assert_eq!(got.map_err(|e| e.kind), Err(AgentLinkErrorKind::NotFound));
        // An agent and conversation that do not belong together are refused.
        let got = resolve(
            &hub,
            AgentLinkTarget::conversation(42, ENV, THREAD).with_agent(6),
        )
        .await;
        assert_eq!(
            got.map_err(|e| e.kind),
            Err(AgentLinkErrorKind::InvalidTarget)
        );
        // An inventory row of another Project never supplies the environment.
        let mut foreign = instances("active", "awake", ENV);
        foreign["data"][0]["project_id"] = json!(99);
        let foreign = Arc::new(hub_inventory(foreign));
        let got = resolve(&foreign, AgentLinkTarget::agent(42, 5)).await;
        assert!(
            matches!(&got, Ok(AgentLinkDisposition::History(h)) if h.reason == AgentLinkHistoryReason::NotReady),
            "{got:?}"
        );
        hub.assert_passive();
        moved.assert_passive();
        foreign.assert_passive();
    }

    fn hub_moved() -> Hub {
        hub_inventory(instances("active", "awake", "env-new"))
    }

    fn hub_inventory(inventory: Value) -> Hub {
        hub(task("awake", "ready", "usable"), inventory)
    }
}
