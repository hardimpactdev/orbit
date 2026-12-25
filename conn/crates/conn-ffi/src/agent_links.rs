//! UniFFI surface of the shared Hub-first task-agent link resolver
//! ([`conn_orbit::AgentLinkResolver`]).
//!
//! [`OrbitCore::resolve_agent_link`] asks Hub where a task-agent link stands before the app
//! registers a linked store, connects an environment or wakes anything. It mirrors the shared
//! resolver's outcomes one for one, and adds the bare-link classification the resolver leaves to
//! its callers:
//!
//! - [`FfiAgentLinkDisposition::Live`], [`FfiAgentLinkDisposition::History`] and
//!   [`FfiAgentLinkDisposition::Revoked`] are [`AgentLinkDisposition`]'s outcomes.
//! - [`FfiAgentLinkDisposition::NotTaskAgent`]: the link names no task (a bare
//!   `conn://thread/{environment}/{thread}`). It stays an ordinary thread link. The resolver only
//!   resolves links whose task is known, so nothing is sent to Hub and no environment-to-task
//!   lookup is made.
//! - [`FfiAgentLinkError`] mirrors [`AgentLinkError`]: never a revocation, never a reason to wake,
//!   read a cached environment or contact a Station.
//!
//! The resolver sends passive `GET` reads only, on the core's Gateway transport.

use conn_orbit::tasks::{AgentRole, ConversationRef};
use conn_orbit::{
    AgentLinkCaptureIssue, AgentLinkDisposition, AgentLinkError, AgentLinkErrorKind,
    AgentLinkHistory, AgentLinkHistoryReason, AgentLinkHistoryState, AgentLinkMessage,
    AgentLinkMessageKind, AgentLinkResolver, AgentLinkRevocation, AgentLinkRevocationReason,
    AgentLinkTarget, AgentLinkTranscript, LiveAgentLink,
};

use crate::orbit::OrbitCore;

/// What a task-agent link names, as parsed from an `orbit://`, `conn://` or `t3://` link, a
/// markdown link or a Tasks panel handoff.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiAgentLinkTarget {
    /// The task. `None` for a bare thread link: [`FfiAgentLinkDisposition::NotTaskAgent`].
    pub task_id: Option<i64>,
    /// Orbit's agent record ID, never a Conn thread ID.
    pub agent_id: Option<i64>,
    /// Hub's attempt ID, when the link names one attempt.
    pub attempt_id: Option<i64>,
    /// The conversation's environment. Set together with `thread_id`, or not at all.
    pub environment_id: Option<String>,
    /// The conversation's thread. Set together with `environment_id`, or not at all.
    pub thread_id: Option<String>,
}

/// A Conn conversation, by its environment and thread.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiAgentLinkConversation {
    pub environment_id: String,
    pub thread_id: String,
}

impl From<ConversationRef> for FfiAgentLinkConversation {
    fn from(conversation: ConversationRef) -> Self {
        Self {
            environment_id: conversation.environment_id,
            thread_id: conversation.thread_id,
        }
    }
}

/// The role of a task agent, as Hub records it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum FfiAgentLinkRole {
    Implementer,
    Reviewer,
    /// A role this version does not name.
    Unknown,
}

impl From<AgentRole> for FfiAgentLinkRole {
    fn from(role: AgentRole) -> Self {
        match role {
            AgentRole::Implementer => Self::Implementer,
            AgentRole::Reviewer => Self::Reviewer,
            AgentRole::Unknown => Self::Unknown,
        }
    }
}

/// Where a task-agent link stands. Mirrors [`AgentLinkDisposition`], plus the bare-link case.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum FfiAgentLinkDisposition {
    /// Open the conversation on its Station: Hub confirmed it awake, ready and usable just now.
    Live { link: FfiLiveAgentLink },
    /// Open the history Hub kept in the hosted Tasks history. Never wake the Instance or contact
    /// its Station for it.
    History { history: FfiAgentLinkHistory },
    /// Hub refused this caller. Clear what the link showed.
    Revoked { revocation: FfiAgentLinkRevocation },
    /// The link names no task: open it as an ordinary thread link. Hub was not asked.
    NotTaskAgent,
}

/// A conversation Hub confirmed reachable on the task's own usable Station.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiLiveAgentLink {
    pub task_id: i64,
    /// `None` for a child thread Hub knows only by its attempt.
    pub agent_id: Option<i64>,
    pub role: Option<FfiAgentLinkRole>,
    /// The task's Station, which is also the conversation's environment.
    pub environment_id: String,
    pub thread_id: String,
}

impl From<LiveAgentLink> for FfiLiveAgentLink {
    fn from(link: LiveAgentLink) -> Self {
        Self {
            task_id: link.task_id,
            agent_id: link.agent_id,
            role: link.role.map(Into::into),
            environment_id: link.environment_id,
            thread_id: link.thread_id,
        }
    }
}

/// Why the link opens history and not the Station. Mirrors [`AgentLinkHistoryReason`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum FfiAgentLinkHistoryReason {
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

impl From<AgentLinkHistoryReason> for FfiAgentLinkHistoryReason {
    fn from(reason: AgentLinkHistoryReason) -> Self {
        match reason {
            AgentLinkHistoryReason::NotStarted => Self::NotStarted,
            AgentLinkHistoryReason::Asleep => Self::Asleep,
            AgentLinkHistoryReason::Gone => Self::Gone,
            AgentLinkHistoryReason::NotReady => Self::NotReady,
            AgentLinkHistoryReason::StaleEnvironment => Self::StaleEnvironment,
            AgentLinkHistoryReason::NoConversation => Self::NoConversation,
        }
    }
}

/// The availability of a kept conversation. Mirrors [`AgentLinkHistoryState`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum FfiAgentLinkHistoryState {
    /// The capture is complete.
    Available,
    /// The capture is partial; `detail` says why.
    Incomplete,
    /// No export was stored, or Hub sent a state this version does not name.
    Unavailable,
    /// `task:archive` deleted the task's history.
    Archived,
}

impl From<AgentLinkHistoryState> for FfiAgentLinkHistoryState {
    fn from(state: AgentLinkHistoryState) -> Self {
        match state {
            AgentLinkHistoryState::Available => Self::Available,
            AgentLinkHistoryState::Incomplete => Self::Incomplete,
            AgentLinkHistoryState::Unavailable => Self::Unavailable,
            AgentLinkHistoryState::Archived => Self::Archived,
        }
    }
}

/// The history a link opens: Hub's metadata, and the saved messages of the agent's current
/// conversation when the shared resolver matched them ([`AgentLinkHistory::transcript`]).
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiAgentLinkHistory {
    pub task_id: i64,
    pub reason: FfiAgentLinkHistoryReason,
    pub agent_id: Option<i64>,
    /// The attempt the resolver selected. `None` when Hub kept no attempt for it.
    pub attempt_id: Option<i64>,
    pub conversation: Option<FfiAgentLinkConversation>,
    pub state: FfiAgentLinkHistoryState,
    /// Hub's reason for an incomplete capture. Never shown as is: use the transcript's `issue`.
    pub detail: Option<String>,
    /// The saved messages of the agent's current top-level conversation, for an `available` or
    /// `incomplete` export the link's agent matched. `None` otherwise.
    pub transcript: Option<FfiAgentLinkTranscript>,
}

impl From<AgentLinkHistory> for FfiAgentLinkHistory {
    fn from(history: AgentLinkHistory) -> Self {
        Self {
            task_id: history.task_id,
            reason: history.reason.into(),
            agent_id: history.agent_id,
            attempt_id: history.attempt_id,
            conversation: history.conversation.map(Into::into),
            state: history.state.into(),
            detail: history.detail,
            transcript: history.transcript.map(Into::into),
        }
    }
}

/// What an export kept of one conversation. Mirrors [`AgentLinkTranscript`]: user and assistant
/// text and proposed plans only, never tool arguments, output, errors or attachments.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiAgentLinkTranscript {
    pub messages: Vec<FfiAgentLinkMessage>,
    /// Tool activity the export left out, when Hub says.
    pub omitted_activity: Option<u64>,
    /// Entries this version does not show.
    pub unreadable: u64,
    /// Messages an incomplete capture left out for their size.
    pub oversized: u64,
    /// Why an incomplete capture is incomplete.
    pub issue: Option<FfiAgentLinkCaptureIssue>,
}

impl From<AgentLinkTranscript> for FfiAgentLinkTranscript {
    fn from(transcript: AgentLinkTranscript) -> Self {
        Self {
            messages: transcript.messages.into_iter().map(Into::into).collect(),
            omitted_activity: transcript.omitted_activity,
            unreadable: transcript.unreadable,
            oversized: transcript.oversized,
            issue: transcript.issue.map(Into::into),
        }
    }
}

/// One saved message. Mirrors [`AgentLinkMessage`].
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiAgentLinkMessage {
    pub id: String,
    pub kind: FfiAgentLinkMessageKind,
    /// `None` when the capture left this message's text out.
    pub text: Option<String>,
    pub timestamp: Option<String>,
}

impl From<AgentLinkMessage> for FfiAgentLinkMessage {
    fn from(message: AgentLinkMessage) -> Self {
        Self {
            id: message.id,
            kind: message.kind.into(),
            text: message.text,
            timestamp: message.timestamp,
        }
    }
}

/// Mirrors [`AgentLinkMessageKind`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum FfiAgentLinkMessageKind {
    User,
    Assistant,
    /// A proposed plan, shown as the assistant's text and never as an actionable plan.
    Plan,
}

impl From<AgentLinkMessageKind> for FfiAgentLinkMessageKind {
    fn from(kind: AgentLinkMessageKind) -> Self {
        match kind {
            AgentLinkMessageKind::User => Self::User,
            AgentLinkMessageKind::Assistant => Self::Assistant,
            AgentLinkMessageKind::Plan => Self::Plan,
        }
    }
}

/// Mirrors [`AgentLinkCaptureIssue`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum FfiAgentLinkCaptureIssue {
    Unavailable,
    TimedOut,
    PageLimit,
    ByteLimit,
    ChildLimit,
    CursorStalled,
    Malformed,
    ChildrenIncomplete,
    PageIncomplete,
    Other,
}

impl From<AgentLinkCaptureIssue> for FfiAgentLinkCaptureIssue {
    fn from(issue: AgentLinkCaptureIssue) -> Self {
        match issue {
            AgentLinkCaptureIssue::Unavailable => Self::Unavailable,
            AgentLinkCaptureIssue::TimedOut => Self::TimedOut,
            AgentLinkCaptureIssue::PageLimit => Self::PageLimit,
            AgentLinkCaptureIssue::ByteLimit => Self::ByteLimit,
            AgentLinkCaptureIssue::ChildLimit => Self::ChildLimit,
            AgentLinkCaptureIssue::CursorStalled => Self::CursorStalled,
            AgentLinkCaptureIssue::Malformed => Self::Malformed,
            AgentLinkCaptureIssue::ChildrenIncomplete => Self::ChildrenIncomplete,
            AgentLinkCaptureIssue::PageIncomplete => Self::PageIncomplete,
            AgentLinkCaptureIssue::Other => Self::Other,
        }
    }
}

/// How Hub refused the caller. Mirrors [`AgentLinkRevocationReason`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, uniffi::Enum)]
pub enum FfiAgentLinkRevocationReason {
    /// 401: the caller is not authenticated.
    Unauthenticated,
    /// 403 `peer.identity_unknown`: this device is not an active Orbit Node.
    NotANode,
    /// 403 `node_access.required`: the access edge is missing or revoked.
    AccessRequired,
    /// Another 403.
    Forbidden,
}

impl From<AgentLinkRevocationReason> for FfiAgentLinkRevocationReason {
    fn from(reason: AgentLinkRevocationReason) -> Self {
        match reason {
            AgentLinkRevocationReason::Unauthenticated => Self::Unauthenticated,
            AgentLinkRevocationReason::NotANode => Self::NotANode,
            AgentLinkRevocationReason::AccessRequired => Self::AccessRequired,
            AgentLinkRevocationReason::Forbidden => Self::Forbidden,
        }
    }
}

/// Hub's refusal, with the message it sent.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct FfiAgentLinkRevocation {
    pub task_id: i64,
    pub reason: FfiAgentLinkRevocationReason,
    pub message: String,
}

impl From<AgentLinkRevocation> for FfiAgentLinkRevocation {
    fn from(revocation: AgentLinkRevocation) -> Self {
        Self {
            task_id: revocation.task_id,
            reason: revocation.reason.into(),
            message: revocation.message,
        }
    }
}

impl From<AgentLinkDisposition> for FfiAgentLinkDisposition {
    fn from(disposition: AgentLinkDisposition) -> Self {
        match disposition {
            AgentLinkDisposition::Live(link) => Self::Live { link: link.into() },
            AgentLinkDisposition::History(history) => Self::History {
                history: history.into(),
            },
            AgentLinkDisposition::Revoked(revocation) => Self::Revoked {
                revocation: revocation.into(),
            },
        }
    }
}

/// A link that could not be resolved. Mirrors [`AgentLinkErrorKind`]; none of these mean the link
/// is revoked, and none allow a wake, a cached environment or a Station call in its place.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, uniffi::Error)]
pub enum FfiAgentLinkError {
    /// No answer, a timeout, or a 5xx or other unexpected status. Retryable.
    #[error("{message}")]
    Transport { message: String },
    /// Hub answered something this contract does not describe.
    #[error("{message}")]
    InvalidResponse { message: String },
    /// Hub does not know the task, or the conversation or agent is not part of it.
    #[error("{message}")]
    NotFound { message: String },
    /// 409 `extension.disabled`: the Tasks extension is off.
    #[error("{message}")]
    Unavailable { message: String },
    /// The link names neither an agent nor a conversation, or parts that do not belong together.
    #[error("{message}")]
    InvalidTarget { message: String },
}

impl From<AgentLinkError> for FfiAgentLinkError {
    fn from(error: AgentLinkError) -> Self {
        let message = error.message;
        match error.kind {
            AgentLinkErrorKind::Transport => Self::Transport { message },
            AgentLinkErrorKind::InvalidResponse => Self::InvalidResponse { message },
            AgentLinkErrorKind::NotFound => Self::NotFound { message },
            AgentLinkErrorKind::Unavailable => Self::Unavailable { message },
            AgentLinkErrorKind::InvalidTarget => Self::InvalidTarget { message },
        }
    }
}

/// The shared resolver's target, or `None` for a bare link that names no task.
fn shared_target(target: FfiAgentLinkTarget) -> Result<Option<AgentLinkTarget>, FfiAgentLinkError> {
    let conversation = match (target.environment_id, target.thread_id) {
        (Some(environment_id), Some(thread_id))
            if !environment_id.trim().is_empty() && !thread_id.trim().is_empty() =>
        {
            Some(ConversationRef {
                environment_id,
                thread_id,
            })
        }
        (None, None) => None,
        _ => {
            return Err(FfiAgentLinkError::InvalidTarget {
                message:
                    "The link must name both the environment and the thread of its conversation."
                        .to_owned(),
            });
        }
    };
    let Some(task_id) = target.task_id else {
        return Ok(None);
    };
    Ok(Some(AgentLinkTarget {
        task_id,
        agent_id: target.agent_id,
        attempt_id: target.attempt_id,
        conversation,
    }))
}

#[uniffi::export]
impl OrbitCore {
    /// Asks Hub where a task-agent link stands, before any linked store, Station connection or
    /// wake. Sends passive `GET` reads only, and none for a bare link
    /// ([`FfiAgentLinkDisposition::NotTaskAgent`]). Dropping the call aborts its reads, so a newer
    /// link can supersede an older one.
    ///
    /// # Errors
    ///
    /// [`FfiAgentLinkError`] when Hub could not be asked or did not resolve the link. A transport
    /// error is retryable; it never stands for revocation.
    pub async fn resolve_agent_link(
        &self,
        target: FfiAgentLinkTarget,
    ) -> Result<FfiAgentLinkDisposition, FfiAgentLinkError> {
        let Some(target) = shared_target(target)? else {
            return Ok(FfiAgentLinkDisposition::NotTaskAgent);
        };
        let resolver = AgentLinkResolver::for_tasks(&self.tasks_client());
        let resolved = self
            .spawn_cancellable_on_rt(async move { Ok(resolver.resolve(&target).await) })
            .await
            .map_err(|_| FfiAgentLinkError::Transport {
                message: "The link could not be resolved because Conn is shutting down.".to_owned(),
            })?;
        resolved.map(Into::into).map_err(Into::into)
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    use conn_orbit::gateway::{GatewayError, GatewayMethod, GatewayRequest, GatewayResponse};
    use serde_json::{Value, json};

    use super::*;
    use crate::orbit::tests::MockGateway;

    const ENV: &str = "env-81";
    const THREAD: &str = "thread-impl";

    /// A Hub answering by path that records every request, to prove no wake or Station call.
    struct Hub {
        orbit: Arc<OrbitCore>,
        seen: Arc<Mutex<Vec<GatewayRequest>>>,
    }

    impl Hub {
        fn new(routes: HashMap<String, (u16, Value)>, down: bool) -> Self {
            Self::paged(routes, HashMap::new(), down)
        }

        /// `pages` answers `task:history` by its `cursor` (`""` for the first page) when set.
        fn paged(
            routes: HashMap<String, (u16, Value)>,
            pages: HashMap<String, Value>,
            down: bool,
        ) -> Self {
            let seen = Arc::new(Mutex::new(Vec::new()));
            let log = Arc::clone(&seen);
            let gateway = MockGateway::new(move |request: GatewayRequest| {
                let answer = if down {
                    Err(GatewayError::Network("ECONNREFUSED".to_owned()))
                } else if request.path.ends_with("/history") && !pages.is_empty() {
                    let cursor = request.query.get("cursor").cloned().unwrap_or_default();
                    Ok(pages.get(&cursor).map_or(
                        GatewayResponse {
                            status: 500,
                            body: "{}".to_owned(),
                        },
                        |page| GatewayResponse {
                            status: 200,
                            body: page.to_string(),
                        },
                    ))
                } else {
                    let (status, body) = routes.get(&request.path).cloned().unwrap_or((
                        500,
                        json!({"error": {"code": "unrouted", "message": "No route."}}),
                    ));
                    Ok(GatewayResponse {
                        status,
                        body: body.to_string(),
                    })
                };
                log.lock().expect("log").push(request);
                answer
            });
            Self {
                orbit: OrbitCore::with_transport(gateway).expect("OrbitCore"),
                seen,
            }
        }

        fn resolve(
            &self,
            target: FfiAgentLinkTarget,
        ) -> Result<FfiAgentLinkDisposition, FfiAgentLinkError> {
            futures::executor::block_on(self.orbit.resolve_agent_link(target))
        }

        fn seen(&self) -> Vec<GatewayRequest> {
            self.seen.lock().expect("seen").clone()
        }

        /// Only passive Hub reads: no wake, no Station session, no environment call, no write.
        fn assert_passive(&self) {
            for request in self.seen() {
                assert_eq!(request.method, GatewayMethod::Get, "{request:?}");
                assert!(request.root, "{request:?}");
                assert!(!request.path.contains("/wake"), "{request:?}");
                assert!(!request.path.contains("/session"), "{request:?}");
                assert!(!request.path.starts_with("/environments"), "{request:?}");
                assert!(
                    conn_orbit::gateway::checked_url(&request).is_ok(),
                    "not allowlisted: {request:?}"
                );
            }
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
            "hub": { "power": power, "setup": setup, "conn_server": station, "available_actions": [] }
        }})
    }

    fn instances(status: &str, power: &str) -> Value {
        json!({ "data": [{
            "id": 81, "project_id": 7, "name": "task-42", "status": status, "power": power,
            "node": "beast", "conn": { "environment_id": ENV }
        }], "meta": {} })
    }

    fn conn(env: &str, thread: &str) -> Value {
        json!({ "environment_id": env, "thread_id": thread, "link": format!("conn://thread/{env}/{thread}") })
    }

    fn agents() -> Value {
        json!({ "data": [
            {
                "id": 5, "role": "implementer", "conn": conn(ENV, THREAD),
                "conversations": [{ "conn": conn("env-old", "thread-round-1") }, { "conn": conn(ENV, THREAD) }]
            },
            { "id": 6, "role": "reviewer", "conn": null, "conversations": [] }
        ]})
    }

    fn attempt(id: i64, env: &str, thread: &str, status: &str) -> Value {
        json!({
            "id": id, "agent_id": 5, "role": "implementer", "subtask_id": null,
            "conn": conn(env, thread),
            "history": { "status": status, "reason": if status == "incomplete" { json!("timeout") } else { Value::Null } },
            "children": []
        })
    }

    fn history(archived: bool, status: &str) -> Value {
        json!({
            "data": {
                "task_id": 42,
                "archived_at": if archived { json!("2026-12-18T10:00:00Z") } else { Value::Null },
                "attempts": [
                    attempt(11, "env-old", "thread-round-1", "complete"),
                    attempt(12, ENV, THREAD, status)
                ],
            },
            "meta": { "next_cursor": null }
        })
    }

    fn routes(task: Value, inventory: Value, history: Value) -> HashMap<String, (u16, Value)> {
        HashMap::from([
            ("/tasks/42".to_owned(), (200, task)),
            ("/instances".to_owned(), (200, inventory)),
            ("/tasks/42/agents".to_owned(), (200, agents())),
            ("/tasks/42/history".to_owned(), (200, history)),
        ])
    }

    fn agent_target(agent_id: i64) -> FfiAgentLinkTarget {
        FfiAgentLinkTarget {
            task_id: Some(42),
            agent_id: Some(agent_id),
            attempt_id: None,
            environment_id: None,
            thread_id: None,
        }
    }

    fn conversation_target(task_id: Option<i64>, thread: &str) -> FfiAgentLinkTarget {
        FfiAgentLinkTarget {
            task_id,
            agent_id: None,
            attempt_id: None,
            environment_id: Some(ENV.to_owned()),
            thread_id: Some(thread.to_owned()),
        }
    }

    #[test]
    fn agent_links_live_opens_the_confirmed_station_conversation() {
        let hub = Hub::new(
            routes(
                task("awake", "ready", "usable"),
                instances("active", "awake"),
                history(false, "complete"),
            ),
            false,
        );
        let expected = FfiAgentLinkDisposition::Live {
            link: FfiLiveAgentLink {
                task_id: 42,
                agent_id: Some(5),
                role: Some(FfiAgentLinkRole::Implementer),
                environment_id: ENV.to_owned(),
                thread_id: THREAD.to_owned(),
            },
        };
        assert_eq!(hub.resolve(agent_target(5)), Ok(expected.clone()));
        assert_eq!(
            hub.resolve(conversation_target(Some(42), THREAD)),
            Ok(expected)
        );
        hub.assert_passive();
        assert!(hub.seen().iter().any(|r| r.path == "/tasks/42"));
    }

    #[test]
    fn agent_links_history_reports_every_state_without_wake() {
        let empty = |issue| {
            Some(FfiAgentLinkTranscript {
                messages: vec![],
                omitted_activity: None,
                unreadable: 0,
                oversized: 0,
                issue,
            })
        };
        for (archived, status, state, detail, transcript) in [
            (
                false,
                "complete",
                FfiAgentLinkHistoryState::Available,
                None,
                empty(None),
            ),
            (
                false,
                "incomplete",
                FfiAgentLinkHistoryState::Incomplete,
                Some("timeout".to_owned()),
                empty(Some(FfiAgentLinkCaptureIssue::Other)),
            ),
            (
                false,
                "unavailable",
                FfiAgentLinkHistoryState::Unavailable,
                None,
                None,
            ),
            (
                true,
                "complete",
                FfiAgentLinkHistoryState::Archived,
                None,
                None,
            ),
        ] {
            let hub = Hub::new(
                routes(
                    task("asleep", "ready", "unavailable"),
                    instances("active", "asleep"),
                    history(archived, status),
                ),
                false,
            );
            assert_eq!(
                hub.resolve(agent_target(5)),
                Ok(FfiAgentLinkDisposition::History {
                    history: FfiAgentLinkHistory {
                        task_id: 42,
                        reason: FfiAgentLinkHistoryReason::Asleep,
                        agent_id: Some(5),
                        attempt_id: Some(12),
                        conversation: Some(FfiAgentLinkConversation {
                            environment_id: ENV.to_owned(),
                            thread_id: THREAD.to_owned(),
                        }),
                        state,
                        detail,
                        transcript,
                    },
                }),
                "{status} archived={archived}"
            );
            hub.assert_passive();
        }

        // An agent with no linkable conversation on a Station Hub did not confirm usable.
        let hub = Hub::new(
            routes(
                task("awake", "ready", "unknown"),
                instances("active", "awake"),
                history(false, "complete"),
            ),
            false,
        );
        let got = hub.resolve(agent_target(6));
        assert!(
            matches!(&got, Ok(FfiAgentLinkDisposition::History { history })
                if history.reason == FfiAgentLinkHistoryReason::NotReady
                    && history.agent_id == Some(6)
                    && history.state == FfiAgentLinkHistoryState::Unavailable),
            "{got:?}"
        );
        hub.assert_passive();
    }

    #[test]
    fn agent_links_revoked_never_reaches_the_station() {
        for (status, code, reason) in [
            (
                401,
                "auth.required",
                FfiAgentLinkRevocationReason::Unauthenticated,
            ),
            (
                403,
                "peer.identity_unknown",
                FfiAgentLinkRevocationReason::NotANode,
            ),
            (
                403,
                "node_access.required",
                FfiAgentLinkRevocationReason::AccessRequired,
            ),
            (403, "other", FfiAgentLinkRevocationReason::Forbidden),
        ] {
            let mut routes = routes(
                task("awake", "ready", "usable"),
                instances("active", "awake"),
                history(false, "complete"),
            );
            routes.insert(
                "/tasks/42".to_owned(),
                (
                    status,
                    json!({"error": {"code": code, "message": "Access revoked."}}),
                ),
            );
            let hub = Hub::new(routes, false);
            assert_eq!(
                hub.resolve(agent_target(5)),
                Ok(FfiAgentLinkDisposition::Revoked {
                    revocation: FfiAgentLinkRevocation {
                        task_id: 42,
                        reason,
                        message: "Access revoked.".to_owned(),
                    },
                }),
                "{status} {code}"
            );
            hub.assert_passive();
        }
    }

    #[test]
    fn agent_links_bare_thread_link_is_not_a_task_agent_and_asks_nothing() {
        let hub = Hub::new(HashMap::new(), false);
        assert_eq!(
            hub.resolve(conversation_target(None, THREAD)),
            Ok(FfiAgentLinkDisposition::NotTaskAgent)
        );
        // No environment-to-task lookup, whatever else the link names.
        let mut with_agent = conversation_target(None, THREAD);
        with_agent.agent_id = Some(5);
        assert_eq!(
            hub.resolve(with_agent),
            Ok(FfiAgentLinkDisposition::NotTaskAgent)
        );
        assert!(hub.seen().is_empty(), "{:?}", hub.seen());
    }

    #[test]
    fn agent_links_transport_error_is_retryable_and_not_revoked() {
        let hub = Hub::new(HashMap::new(), true);
        let got = hub.resolve(agent_target(5));
        assert!(
            matches!(&got, Err(FfiAgentLinkError::Transport { message }) if message.contains("did not answer")),
            "{got:?}"
        );
        hub.assert_passive();

        // A 5xx is a transport error too, never a revocation.
        let mut down = routes(
            task("awake", "ready", "usable"),
            instances("active", "awake"),
            history(false, "complete"),
        );
        down.insert(
            "/tasks/42/agents".to_owned(),
            (
                503,
                json!({"error": {"code": "unavailable", "message": "Try later."}}),
            ),
        );
        let hub = Hub::new(down, false);
        assert_eq!(
            hub.resolve(agent_target(5)),
            Err(FfiAgentLinkError::Transport {
                message: "Try later.".to_owned()
            })
        );
        hub.assert_passive();
    }

    #[test]
    fn agent_links_errors_mirror_the_shared_kinds() {
        let hub = Hub::new(HashMap::new(), false);
        // A half-named conversation is refused before any request.
        let mut half = agent_target(5);
        half.thread_id = Some(THREAD.to_owned());
        assert!(matches!(
            hub.resolve(half),
            Err(FfiAgentLinkError::InvalidTarget { .. })
        ));
        // A task naming nothing else is refused by the shared resolver, also before any request.
        let mut empty = agent_target(5);
        empty.agent_id = None;
        assert!(matches!(
            hub.resolve(empty),
            Err(FfiAgentLinkError::InvalidTarget { .. })
        ));
        assert!(hub.seen().is_empty());

        let mut missing = routes(
            task("awake", "ready", "usable"),
            instances("active", "awake"),
            history(false, "complete"),
        );
        missing.insert(
            "/tasks/42".to_owned(),
            (
                404,
                json!({"error": {"code": "not_found", "message": "No task."}}),
            ),
        );
        let hub = Hub::new(missing, false);
        assert_eq!(
            hub.resolve(agent_target(5)),
            Err(FfiAgentLinkError::NotFound {
                message: "No task.".to_owned()
            })
        );

        let mut disabled = routes(
            task("awake", "ready", "usable"),
            instances("active", "awake"),
            history(false, "complete"),
        );
        disabled.insert(
            "/tasks/42".to_owned(),
            (
                409,
                json!({"error": {"code": "extension.disabled", "message": "Tasks is off."}}),
            ),
        );
        let hub = Hub::new(disabled, false);
        assert!(matches!(
            hub.resolve(agent_target(5)),
            Err(FfiAgentLinkError::Unavailable { .. })
        ));

        let mut garbled = routes(
            task("awake", "ready", "usable"),
            instances("active", "awake"),
            history(false, "complete"),
        );
        garbled.insert("/tasks/42/agents".to_owned(), (200, json!({"data": {}})));
        let hub = Hub::new(garbled, false);
        assert!(matches!(
            hub.resolve(agent_target(5)),
            Err(FfiAgentLinkError::InvalidResponse { .. })
        ));
        hub.assert_passive();
    }

    const SECRET: &str = "synthetic-secret-7f3a";

    fn reviewer_routes(current: Value) -> HashMap<String, (u16, Value)> {
        let mut routes = routes(
            task("asleep", "ready", "unavailable"),
            instances("active", "asleep"),
            json!({}),
        );
        routes.remove("/tasks/42/history");
        routes.insert(
            "/tasks/42/agents".to_owned(),
            (
                200,
                json!({ "data": [{
                    "id": 6, "role": "reviewer", "conn": current,
                    "conversations": [{ "conn": conn(ENV, "review-1") }, { "conn": conn(ENV, "review-2") }]
                }]}),
            ),
        );
        routes
    }

    fn review_attempt(id: i64, thread: &str, history: Value) -> Value {
        json!({
            "id": id, "agent_id": 6, "role": "reviewer", "subtask_id": null,
            "conn": conn(ENV, thread), "history": history, "children": []
        })
    }

    fn review_page(task_id: i64, attempts: Value, next: Option<&str>) -> Value {
        json!({
            "data": { "task_id": task_id, "archived_at": null, "attempts": attempts },
            "meta": { "next_cursor": next }
        })
    }

    fn review_export(status: &str, reason: Value) -> Value {
        json!({
            "status": status, "reason": reason, "omitted": null, "envelope_version": 1,
            "exported_at": "2026-12-20T09:05:00Z",
            "messages": [
                { "itemId": "u1", "type": "user_message", "role": "user", "text": "Review it",
                  "attachmentCount": 0, "startedAt": "2026-12-20T09:00:00Z" },
                { "itemId": "a1", "type": "assistant_message", "role": "assistant",
                  "text": "See [diff](https://example.invalid/d).", "attachmentCount": 0, "streaming": false },
                { "itemId": "a2", "type": "assistant_message", "role": "assistant", "text": null,
                  "textOmitted": true, "attachmentCount": 0, "streaming": false },
                { "itemId": "t1", "type": "tool_call", "role": "assistant", "text": SECRET },
                { "itemId": "p1", "type": "proposed_plan", "role": "assistant", "text": "1. Ship",
                  "streaming": false }
            ],
            "tool_activity": { "omitted_items": 118 }
        })
    }

    /// The older round on the first page, the current one on the second.
    fn review_pages(newer: Value) -> HashMap<String, Value> {
        let older = review_attempt(1546, "review-1", review_export("complete", Value::Null));
        HashMap::from([
            (String::new(), review_page(42, json!([older]), Some("0a"))),
            ("0a".to_owned(), review_page(42, json!([newer]), None)),
        ])
    }

    fn message(id: &str, kind: FfiAgentLinkMessageKind, text: Option<&str>) -> FfiAgentLinkMessage {
        FfiAgentLinkMessage {
            id: id.to_owned(),
            kind,
            text: text.map(str::to_owned),
            timestamp: (id == "u1").then(|| "2026-12-20T09:00:00Z".to_owned()),
        }
    }

    #[test]
    fn agent_links_saved_conversation_crosses_the_bridge_in_order() {
        let newer = review_attempt(1549, "review-2", review_export("complete", Value::Null));
        let hub = Hub::paged(
            reviewer_routes(conn(ENV, "review-2")),
            review_pages(newer),
            false,
        );
        let got = hub.resolve(agent_target(6));
        assert_eq!(
            got,
            Ok(FfiAgentLinkDisposition::History {
                history: FfiAgentLinkHistory {
                    task_id: 42,
                    reason: FfiAgentLinkHistoryReason::Asleep,
                    agent_id: Some(6),
                    attempt_id: Some(1549),
                    conversation: Some(FfiAgentLinkConversation {
                        environment_id: ENV.to_owned(),
                        thread_id: "review-2".to_owned(),
                    }),
                    state: FfiAgentLinkHistoryState::Available,
                    detail: None,
                    transcript: Some(FfiAgentLinkTranscript {
                        messages: vec![
                            message("u1", FfiAgentLinkMessageKind::User, Some("Review it")),
                            message(
                                "a1",
                                FfiAgentLinkMessageKind::Assistant,
                                Some("See [diff](https://example.invalid/d).")
                            ),
                            message("a2", FfiAgentLinkMessageKind::Assistant, None),
                            message("p1", FfiAgentLinkMessageKind::Plan, Some("1. Ship")),
                        ],
                        omitted_activity: Some(118),
                        unreadable: 1,
                        oversized: 0,
                        issue: None,
                    }),
                },
            })
        );
        assert!(!format!("{got:?}").contains(SECRET));
        hub.assert_passive();

        // Incomplete: the text that was kept, with the issue by its code.
        let newer = review_attempt(
            1549,
            "review-2",
            review_export("incomplete", json!("capture_byte_limit: too large")),
        );
        let hub = Hub::paged(
            reviewer_routes(conn(ENV, "review-2")),
            review_pages(newer),
            false,
        );
        let Ok(FfiAgentLinkDisposition::History { history }) = hub.resolve(agent_target(6)) else {
            panic!("history");
        };
        assert_eq!(history.state, FfiAgentLinkHistoryState::Incomplete);
        let transcript = history.transcript.expect("transcript");
        assert_eq!(transcript.issue, Some(FfiAgentLinkCaptureIssue::ByteLimit));
        assert_eq!(transcript.messages.len(), 4);
        hub.assert_passive();
    }

    #[test]
    fn agent_links_saved_conversation_fails_closed_across_the_bridge() {
        let newer = || review_attempt(1549, "review-2", review_export("complete", Value::Null));
        // No current conn on the fresh roster: never the latest attempt's text.
        let hub = Hub::paged(reviewer_routes(Value::Null), review_pages(newer()), false);
        let got = hub.resolve(agent_target(6));
        assert!(
            matches!(&got, Ok(FfiAgentLinkDisposition::History { history })
                if history.transcript.is_none()
                    && history.reason == FfiAgentLinkHistoryReason::Asleep),
            "{got:?}"
        );
        // The wrong task's page, or a stalled cursor: a load failure, never an empty history.
        let mut pages = review_pages(newer());
        pages.insert(String::new(), review_page(7, json!([newer()]), None));
        let hub = Hub::paged(reviewer_routes(conn(ENV, "review-2")), pages, false);
        assert!(matches!(
            hub.resolve(agent_target(6)),
            Err(FfiAgentLinkError::InvalidResponse { .. })
        ));
        let mut pages = review_pages(newer());
        pages.insert("0a".to_owned(), review_page(42, json!([]), Some("0a")));
        let hub = Hub::paged(reviewer_routes(conn(ENV, "review-2")), pages, false);
        assert!(matches!(
            hub.resolve(agent_target(6)),
            Err(FfiAgentLinkError::InvalidResponse { .. })
        ));
        hub.assert_passive();
        // Refused or unreachable history reads carry no text and no secret.
        for (status, code) in [(401, "auth.required"), (403, "other"), (503, "busy")] {
            let mut routes = reviewer_routes(conn(ENV, "review-2"));
            routes.insert(
                "/tasks/42/history".to_owned(),
                (
                    status,
                    json!({ "error": { "code": code, "message": "No.", "detail": SECRET } }),
                ),
            );
            let hub = Hub::new(routes, false);
            let got = hub.resolve(agent_target(6));
            match status {
                503 => assert!(
                    matches!(got, Err(FfiAgentLinkError::Transport { .. })),
                    "{got:?}"
                ),
                _ => assert!(
                    matches!(got, Ok(FfiAgentLinkDisposition::Revoked { .. })),
                    "{got:?}"
                ),
            }
            assert!(!format!("{got:?}").contains(SECRET));
            hub.assert_passive();
        }
    }
}
