//! A task agent's conversation, shown read-only as a page of the Tasks panel (Nick, 2026-11-30):
//! the agent of an Orbit task runs in the task's copy, a machine the user did not link, so its
//! thread never takes over the main chat or lists in the sidebar. While the page is open the
//! app holds that thread open and its machine connected (a reason in [`ConnApp::linked_demand`])
//! and feeds the page's own chat.
//!
//! The page is keyed by `(environment, thread)` throughout: it opens, reads and connects its
//! thread on its own environment, never on the one the thread id alone resolves to, so a thread
//! with the same id on the primary environment never takes its place. When the Gateway refuses
//! the machine's session, the page ends with that error and shows nothing of the thread.

use gpui_kit::{AppContext as _, Context, Entity, Window};

use super::ConnApp;
use super::thread_links::LinkEnvironment;
use crate::chat::ChatView;

/// The agent conversation the Tasks panel shows.
pub(super) struct TaskAgentView {
    /// The Orbit target it runs on, or the primary environment's id.
    pub(super) environment: String,
    pub(super) thread: String,
    /// The page's read-only chat.
    chat: Entity<ChatView>,
    /// Why the page ended: the Gateway refused its machine. The page then holds, opens and
    /// shows nothing of the thread.
    error: Option<String>,
}

/// What the Tasks panel's agent page shows, for the automation hook and tests.
#[cfg(any(test, feature = "automation"))]
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TaskAgentSnapshot {
    /// The Orbit target it runs on, or the primary environment's id.
    pub(crate) environment: String,
    pub(crate) thread: String,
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
}

impl ConnApp {
    /// Shows `thread_id` on `environment_id` (as a task's agent row names it) in the Tasks
    /// panel's agent page, connecting that machine through Orbit when needed.
    pub(crate) fn open_task_agent(
        &mut self,
        environment_id: &str,
        thread_id: &str,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let primary = self.primary_environment_id();
        let environment = match self.link_environment(environment_id) {
            LinkEnvironment::Target(target) => target,
            LinkEnvironment::Primary => primary.clone(),
            LinkEnvironment::Unknown => environment_id.to_owned(),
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
        });
        self.task_agent = Some(TaskAgentView {
            environment: environment.clone(),
            thread: thread_id.to_owned(),
            chat: chat.clone(),
            error: None,
        });
        self.right_panel.update(cx, |panel, cx| {
            panel.set_task_agent_chat(Some(chat), cx);
            panel.set_task_agent_error(None, cx);
        });
        if environment != primary && self.linked_connection(&environment).is_none() {
            self.link_child_environment(&environment, cx);
        } else {
            self.sync_linked_environments(cx);
        }
        self.sync_open_threads(cx);
        self.sync_task_agent_chat(cx);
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
            .filter(|view| view.thread == thread_id && view.error.is_none())
            .map(|view| view.environment.as_str())
    }

    /// The agent page's thread id, for the threads the app keeps open.
    pub(super) fn task_agent_thread(&self) -> Option<&str> {
        self.task_agent.as_ref().map(|view| view.thread.as_str())
    }

    /// The agent page's thread as the thread stores key it: the primary server's URL or the
    /// linked environment's Orbit id, and the thread id. `None` when no page is open, it ended,
    /// or its primary environment has no server.
    pub(super) fn task_agent_key(&self) -> Option<(String, String)> {
        let view = self
            .task_agent
            .as_ref()
            .filter(|view| view.error.is_none())?;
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
        let Some(view) = self
            .task_agent
            .as_mut()
            .filter(|view| view.environment == environment_id && view.error.is_none())
        else {
            return false;
        };
        let Some(message) = session_denial_message(error) else {
            return false;
        };
        view.error = Some(message.clone());
        let chat = view.chat.clone();
        chat.update(cx, |chat, cx| {
            chat.set_thread(None, None, |_| crate::chat::SenderView::default(), cx);
            chat.set_connection(None, cx);
        });
        self.right_panel.update(cx, |panel, cx| {
            panel.set_task_agent_error(Some(message), cx)
        });
        self.sync_linked_environments(cx);
        self.sync_open_threads(cx);
        cx.notify();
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
            shown_thread: chat.shown_thread_id().map(str::to_owned),
            message_ids: chat.rendered_message_ids(),
            read_only: chat.is_read_only(),
            error: view.error.clone(),
            overlay_error,
            shows_conversation,
        })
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
