//! A task agent's conversation, shown read-only as a page of the Tasks panel (Nick, 2026-11-30):
//! the agent of an Orbit task runs in the task's copy, a machine the user did not link, so its
//! thread never takes over the main chat or lists in the sidebar. While the page is open the
//! app holds that thread open and its machine connected (a reason in [`ConnApp::linked_demand`])
//! and feeds the page's own chat.
//!
//! Hub decides first (4D-2): the page asks `AgentLinkResolver` whether the conversation is live
//! before it holds, wakes or contacts anything. A live one opens as below; one whose machine is
//! asleep, gone or ended shows where Hub kept its history; a refused or unanswered one ends
//! with words. Only a live page holds its thread and machine, and the page never wakes one.
//!
//! The page is keyed by `(environment, thread)` throughout: it opens, reads and connects its
//! thread on its own environment, never on the one the thread id alone resolves to, so a thread
//! with the same id on the primary environment never takes its place. When the Gateway refuses
//! the machine's session, the page ends with that error and shows nothing of the thread.

use std::sync::atomic::{AtomicU64, Ordering};

use conn_desktop::orbit::agent_links::AgentLinkErrorReason;
use conn_desktop::orbit::{
    AgentHistoryState, AgentLinkDisposition, AgentLinkError, AgentLinkHistory, AgentLinkRevoked,
    AgentLinkTarget, HistoryReason, RevokedReason,
};
use gpui_kit::{AppContext as _, Context, Entity, Window};

use super::ConnApp;
use super::thread_links::LinkEnvironment;
use crate::chat::ChatView;
use crate::panels::TaskAgentHistoryNotice;

/// Tells one open of the agent page from the next, so a late Hub answer for a page the user
/// already left (or reopened on another agent) changes nothing.
static OPEN_GENERATION: AtomicU64 = AtomicU64::new(0);

/// The agent conversation the Tasks panel shows.
pub(super) struct TaskAgentView {
    /// The Orbit target it runs on, or the primary environment's id.
    pub(super) environment: String,
    pub(super) thread: String,
    /// The task the Tasks panel showed it in; `None` for a bare open.
    task_id: Option<i64>,
    /// The page's read-only chat.
    chat: Entity<ChatView>,
    phase: TaskAgentPhase,
    generation: u64,
}

/// Where the agent page is. Only [`TaskAgentPhase::Live`] holds the thread open and its machine
/// connected: before Hub answers, and after any other answer, nothing wakes or contacts it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum TaskAgentPhase {
    /// Asking Hub whether the conversation is live (`AgentLinkResolver`).
    Resolving,
    /// Hub just confirmed the machine awake and its Station usable for this thread.
    Live,
    /// Hub says the conversation is no longer live; the page shows where its history is.
    History(AgentLinkHistory),
    /// The page ended: Hub or the Gateway refused it, or Hub could not be asked.
    Ended(String),
}

impl TaskAgentPhase {
    #[cfg(any(test, feature = "automation"))]
    fn name(&self) -> &'static str {
        match self {
            Self::Resolving => "resolving",
            Self::Live => "live",
            Self::History(_) => "history",
            Self::Ended(_) => "ended",
        }
    }
}

/// What the Tasks panel's agent page shows, for the automation hook and tests.
#[cfg(any(test, feature = "automation"))]
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TaskAgentSnapshot {
    /// The Orbit target it runs on, or the primary environment's id.
    pub(crate) environment: String,
    pub(crate) thread: String,
    /// The task the page was opened for.
    pub(crate) task_id: Option<i64>,
    /// `resolving`, `live`, `history` or `ended`.
    pub(crate) phase: &'static str,
    /// The thread the page's chat draws now, if any.
    pub(crate) shown_thread: Option<String>,
    /// The ids of the user and assistant messages the page's chat draws.
    pub(crate) message_ids: Vec<String>,
    /// Whether the page's chat is read-only, so it draws no composer.
    pub(crate) read_only: bool,
    /// The terminal error the page ended with.
    pub(crate) error: Option<String>,
    /// The terminal error the Tasks panel's overlay draws in place of the conversation.
    pub(crate) overlay_error: Option<String>,
    /// Whether the overlay draws the conversation (it has a chat and no terminal error).
    pub(crate) shows_conversation: bool,
    /// The kept history's state when the page shows history: `available`, `incomplete`,
    /// `unavailable` or `archived`.
    pub(crate) history_state: Option<&'static str>,
}

impl ConnApp {
    /// Shows `thread_id` on `environment_id` (as a task's agent row names it) in the Tasks
    /// panel's agent page. Hub decides first ([`crate::orbit_sync::resolve_agent_link`]): until
    /// it confirms the conversation live, the page holds nothing, wakes nothing and contacts no
    /// Station. `task_id` is the task the Tasks panel showed; without it, Hub's own fleet and
    /// task records name the task, never the thread id alone.
    pub(crate) fn open_task_agent(
        &mut self,
        environment_id: &str,
        thread_id: &str,
        task_id: Option<i64>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let primary = self.primary_environment_id();
        let (environment, hub_environment) = match self.link_environment(environment_id) {
            LinkEnvironment::Target(target) => (target.clone(), target),
            LinkEnvironment::Primary => (primary.clone(), environment_id.to_owned()),
            LinkEnvironment::Unknown => (environment_id.to_owned(), environment_id.to_owned()),
        };
        let chat = match self.task_agent.take() {
            Some(view) => view.chat,
            None => {
                let tokens = self.tokens.clone();
                let owner = cx.entity();
                let slots = self.regions.task_badges.clone();
                cx.new(|cx| {
                    let mut chat = ChatView::new(tokens, None, window, cx);
                    chat.set_read_only(true, cx);
                    chat.bind_badges(&owner, slots, cx);
                    chat
                })
            }
        };
        // A new agent starts from an empty page, not the last one's rows.
        chat.update(cx, |chat, cx| {
            chat.set_thread(None, None, |_| crate::chat::SenderView::default(), cx);
            chat.set_connection(None, cx);
        });
        let generation = OPEN_GENERATION.fetch_add(1, Ordering::Relaxed) + 1;
        self.task_agent = Some(TaskAgentView {
            environment: environment.clone(),
            thread: thread_id.to_owned(),
            task_id,
            chat,
            phase: TaskAgentPhase::Resolving,
            generation,
        });
        self.right_panel
            .update(cx, |panel, cx| panel.set_task_agent_resolving(cx));
        // The last page's machine and thread go; this one's wait for Hub.
        self.sync_linked_environments(cx);
        self.sync_open_threads(cx);

        // A bare open on this machine's own server is local navigation: no Orbit task to ask.
        if task_id.is_none() && environment == primary {
            self.task_agent_go_live(cx);
            return;
        }
        let target = AgentLinkTarget {
            task_id,
            environment_id: hub_environment,
            thread_id: thread_id.to_owned(),
            agent_id: None,
            attempt_id: None,
        };
        let task = crate::live::RT.spawn(crate::orbit_sync::resolve_agent_link(target));
        cx.spawn(async move |this, cx| {
            let outcome = task.await.unwrap_or_else(|_| {
                Err(AgentLinkError {
                    reason: AgentLinkErrorReason::Unreachable,
                    message: "The Orbit Gateway did not answer.".to_owned(),
                })
            });
            let _ = this.update(cx, |app, cx| {
                app.apply_task_agent_link(generation, outcome, cx);
            });
        })
        .detach();
        cx.notify();
    }

    /// Acts on Hub's answer for the page opened as `generation`.
    pub(super) fn apply_task_agent_link(
        &mut self,
        generation: u64,
        outcome: Result<AgentLinkDisposition, AgentLinkError>,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(view) = self.task_agent.as_ref().filter(|view| {
            view.generation == generation && view.phase == TaskAgentPhase::Resolving
        }) else {
            return;
        };
        let task_id = view.task_id;
        let environment = view.environment.clone();
        match outcome {
            Ok(AgentLinkDisposition::Live(_)) => self.task_agent_go_live(cx),
            Ok(AgentLinkDisposition::History(history)) => self.task_agent_history(history, cx),
            Ok(AgentLinkDisposition::Revoked(revoked)) => {
                self.end_task_agent(revoked_message(&revoked), cx);
            }
            Ok(AgentLinkDisposition::NotTaskAgent(_)) => {
                // A bare open whose machine Hub ties to no task: an ordinary thread. It opens
                // only on a machine that is up; this open never wakes one or asks a gone one.
                match self.passive_open_block(&environment) {
                    Some(message) => self.end_task_agent(message, cx),
                    None => self.task_agent_go_live(cx),
                }
            }
            Err(error) => self.end_task_agent(error_message(task_id, &error), cx),
        }
    }

    /// Hub confirmed the page's conversation live: the page holds its thread open and its
    /// machine connected, and draws the thread. Never a wake: Hub just reported it awake.
    fn task_agent_go_live(&mut self, cx: &mut Context<'_, Self>) {
        let primary = self.primary_environment_id();
        let Some(view) = self.task_agent.as_mut() else {
            return;
        };
        view.phase = TaskAgentPhase::Live;
        let environment = view.environment.clone();
        let chat = view.chat.clone();
        self.right_panel.update(cx, |panel, cx| {
            panel.set_task_agent_chat(Some(chat), cx);
            panel.set_task_agent_error(None, cx);
        });
        if environment != primary && self.linked_connection(&environment).is_none() {
            self.hold_child_environment(&environment, cx);
        } else {
            self.sync_linked_environments(cx);
        }
        self.sync_open_threads(cx);
        self.sync_task_agent_chat(cx);
        cx.notify();
    }

    /// Hub says the conversation is no longer live: the page shows where its kept history is,
    /// with the state Hub kept, and holds, wakes and asks nothing.
    fn task_agent_history(&mut self, history: AgentLinkHistory, cx: &mut Context<'_, Self>) {
        let Some(view) = self.task_agent.as_mut() else {
            return;
        };
        let notice = history_notice(&history);
        view.phase = TaskAgentPhase::History(history);
        self.right_panel
            .update(cx, |panel, cx| panel.set_task_agent_history(notice, cx));
        cx.notify();
    }

    /// Ends the page with `message`: nothing of the thread shows, and its machine is not held.
    fn end_task_agent(&mut self, message: String, cx: &mut Context<'_, Self>) {
        let Some(view) = self.task_agent.as_mut() else {
            return;
        };
        view.phase = TaskAgentPhase::Ended(message.clone());
        let chat = view.chat.clone();
        chat.update(cx, |chat, cx| {
            chat.set_thread(None, None, |_| crate::chat::SenderView::default(), cx);
            chat.set_connection(None, cx);
        });
        self.right_panel.update(cx, |panel, cx| {
            panel.set_task_agent_error(Some(message), cx);
        });
        self.sync_linked_environments(cx);
        self.sync_open_threads(cx);
        cx.notify();
    }

    /// Closes the Tasks panel's agent page: its thread and, when nothing else needs it, its
    /// machine are let go.
    pub(crate) fn close_task_agent(&mut self, cx: &mut Context<'_, Self>) {
        if self.task_agent.take().is_none() {
            return;
        }
        self.right_panel
            .update(cx, |panel, cx| panel.set_task_agent_chat(None, cx));
        self.sync_linked_environments(cx);
        self.sync_open_threads(cx);
    }

    /// The machine the agent page shows `thread_id` from (for [`Self::linked_demand`] and the
    /// id-only fallback of [`Self::linked_environment_of_thread`]). `None` once it ended.
    pub(super) fn task_agent_environment(&self, thread_id: &str) -> Option<&str> {
        self.task_agent
            .as_ref()
            .filter(|view| view.thread == thread_id && view.phase == TaskAgentPhase::Live)
            .map(|view| view.environment.as_str())
    }

    /// The agent page's thread id, for the threads the app keeps open. `None` until Hub
    /// confirmed it live, and once it ended.
    pub(super) fn task_agent_thread(&self) -> Option<&str> {
        self.task_agent
            .as_ref()
            .filter(|view| view.phase == TaskAgentPhase::Live)
            .map(|view| view.thread.as_str())
    }

    /// The agent page's thread as the thread stores key it: the primary server's URL or the
    /// linked environment's Orbit id, and the thread id. `None` when no page is open, it ended,
    /// or its primary environment has no server.
    pub(super) fn task_agent_key(&self) -> Option<(String, String)> {
        let view = self
            .task_agent
            .as_ref()
            .filter(|view| view.phase == TaskAgentPhase::Live)?;
        let env = if view.environment == self.primary_environment_id() {
            self.server_url.clone()?
        } else {
            view.environment.clone()
        };
        Some((env, view.thread.clone()))
    }

    /// Ends the agent page with `message` when the Gateway refused the session of the machine
    /// it runs on (`environment_id`): the page lets its thread and machine go, shows no row of
    /// the thread and asks no other machine for it. A refusal of another machine, or one that
    /// may pass on retry, changes nothing.
    pub(super) fn task_agent_session_refused(
        &mut self,
        environment_id: &str,
        error: &conn_desktop::orbit::ProfileError,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        if !self.task_agent.as_ref().is_some_and(|view| {
            view.environment == environment_id && view.phase == TaskAgentPhase::Live
        }) {
            return false;
        }
        let Some(message) = session_denial_message(error) else {
            return false;
        };
        self.end_task_agent(message, cx);
        true
    }

    /// Draws the agent page's thread as its own environment holds it now. Cheap when nothing
    /// changed.
    pub(super) fn sync_task_agent_chat(&mut self, cx: &mut Context<'_, Self>) {
        let Some(chat) = self.task_agent.as_ref().map(|view| view.chat.clone()) else {
            return;
        };
        let Some((env, thread_id)) = self.task_agent_key() else {
            // Ended (or no primary server): nothing of the thread shows.
            chat.update(cx, |chat, cx| {
                chat.set_thread(None, None, |_| crate::chat::SenderView::default(), cx);
            });
            return;
        };
        let connection = self.connection_for_env(&env);
        chat.update(cx, |chat, cx| {
            chat.set_connection(connection, cx);
            // The page heads it with the task's title and the agent's role, not the thread's.
            chat.set_thread(
                self.thread_in(&env, &thread_id),
                None,
                |sender| self.agent_sender_view(sender, None),
                cx,
            );
        });
    }

    /// What the agent page shows now, for the automation hook and tests.
    #[cfg(any(test, feature = "automation"))]
    pub(crate) fn task_agent_snapshot(&self, cx: &gpui_kit::App) -> Option<TaskAgentSnapshot> {
        let view = self.task_agent.as_ref()?;
        let chat = view.chat.read(cx);
        let (overlay_error, shows_conversation) = self
            .right_panel
            .read(cx)
            .task_agent_overlay_state()
            .unwrap_or_default();
        Some(TaskAgentSnapshot {
            environment: view.environment.clone(),
            thread: view.thread.clone(),
            task_id: view.task_id,
            phase: view.phase.name(),
            shown_thread: chat.shown_thread_id().map(str::to_owned),
            message_ids: chat.rendered_message_ids(),
            read_only: chat.is_read_only(),
            error: match &view.phase {
                TaskAgentPhase::Ended(message) => Some(message.clone()),
                _ => None,
            },
            overlay_error,
            shows_conversation,
            history_state: match &view.phase {
                TaskAgentPhase::History(history) => Some(state_name(history.state)),
                _ => None,
            },
        })
    }

    /// Test helper: the Instance a wake was sent for and is still waited on, if any.
    #[cfg(test)]
    pub(crate) fn waking_instance_for_test(&self) -> Option<i64> {
        self.orbit.waking_instance_id
    }

    /// Test helper: the agent page's machine and thread.
    #[cfg(test)]
    pub(crate) fn task_agent_for_test(&self) -> Option<(String, String)> {
        self.task_agent
            .as_ref()
            .map(|view| (view.environment.clone(), view.thread.clone()))
    }
}

/// The page's words for a refused session, when the refusal is final: the Gateway denied this
/// device the machine (`401`/`403`) or the machine is gone (`404`). `None` for a failure a later
/// try may get past (unreachable, timed out, busy).
fn session_denial_message(error: &conn_desktop::orbit::ProfileError) -> Option<String> {
    let conn_desktop::orbit::ProfileError::Gateway { code, status, .. } = error else {
        return None;
    };
    match status {
        401 | 403 => Some(format!(
            "You don’t have access to this agent’s machine ({code})."
        )),
        404 => Some(format!("This agent’s machine is no longer there ({code}).")),
        _ => None,
    }
}

/// The page's words for a link Hub refused. Hub's own message stays out: it can name more than
/// this device may see.
pub(super) fn revoked_message(revoked: &AgentLinkRevoked) -> String {
    match revoked.reason {
        RevokedReason::TaskNotFound => "This agent’s task is no longer in Orbit.".to_owned(),
        RevokedReason::Unauthenticated => {
            "Orbit didn’t accept this device. Sign in to Orbit again to open this agent.".to_owned()
        }
        RevokedReason::NotANode => {
            "This device is no longer an Orbit Node, so it can’t open this agent.".to_owned()
        }
        RevokedReason::AccessRequired | RevokedReason::Denied => {
            "You no longer have access to this agent’s task.".to_owned()
        }
    }
}

/// The page's words when Hub could not be asked. Never a revocation: a later try may pass.
pub(super) fn error_message(task_id: Option<i64>, error: &AgentLinkError) -> String {
    let what = task_id.map_or_else(|| "this agent".to_owned(), |id| format!("task #{id}"));
    match error.reason {
        AgentLinkErrorReason::Unreachable => {
            format!("Couldn’t reach Orbit to check {what}. Nothing was woken; try again.")
        }
        AgentLinkErrorReason::InvalidResponse | AgentLinkErrorReason::Gateway => {
            format!("Orbit couldn’t confirm {what} is live, so it stays closed. Try again later.")
        }
    }
}

/// Why the conversation is not live, in the user's words.
pub(super) fn history_reason(reason: HistoryReason) -> &'static str {
    match reason {
        HistoryReason::Asleep => "This agent’s machine is asleep, so its conversation isn’t live.",
        HistoryReason::Gone => "This agent’s machine is gone.",
        HistoryReason::Ended => "This task has ended.",
        HistoryReason::NotReady => "This agent’s machine isn’t ready yet.",
        HistoryReason::Mismatch => {
            "Orbit doesn’t list this conversation as one of the task’s agents."
        }
    }
}

/// What Hub kept of the conversation, in the user's words.
pub(super) fn history_availability(state: AgentHistoryState) -> &'static str {
    match state {
        AgentHistoryState::Available => "Its history is kept in the task.",
        AgentHistoryState::Incomplete => "Its kept history is incomplete.",
        AgentHistoryState::Unavailable => "Orbit kept no history of it.",
        AgentHistoryState::Archived => "The task is archived and its history was removed.",
    }
}

fn history_notice(history: &AgentLinkHistory) -> TaskAgentHistoryNotice {
    TaskAgentHistoryNotice {
        task_id: history.task_id,
        reason: history_reason(history.reason).to_owned(),
        availability: history_availability(history.state).to_owned(),
        state: history.state,
    }
}

#[cfg(any(test, feature = "automation"))]
fn state_name(state: AgentHistoryState) -> &'static str {
    match state {
        AgentHistoryState::Available => "available",
        AgentHistoryState::Incomplete => "incomplete",
        AgentHistoryState::Unavailable => "unavailable",
        AgentHistoryState::Archived => "archived",
    }
}
