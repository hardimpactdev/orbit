//! A task agent's conversation, shown read-only as a page of the task panel that opened it
//! (Nick, 2026-11-30): the agent of an Orbit task runs in the task's copy, a machine the user did
//! not link, so its thread never takes over the main chat or lists in the sidebar. While the page is open the
//! app holds that thread open and its machine connected (a reason in [`ConnMacApp::linked_demand`])
//! and feeds the page's own chat.
//!
//! The page is keyed by `(environment, thread)` throughout: it opens, reads and connects its
//! thread on its own environment, never on the one the thread id alone resolves to, so a thread
//! with the same id on the primary environment never takes its place. When the Hub refuses
//! the machine's session, the page ends with that error and shows nothing of the thread.
//!
//! Hub first (slice 4D-2): an agent row that names its task asks Hub where the link stands
//! ([`crate::orbit_sync::resolve_agent_link`]) before the page reads a cached thread, wakes an
//! Instance or contacts a Conn Server. Only a fresh `Live` answer opens the conversation; `History`
//! ends the page with what Hub kept (the task's history viewer has it), `Revoked` and a failed
//! read end it with an error. None of them wakes the Instance or reaches its Conn Server. A row
//! without a task never guesses one from its thread id: it opens an awake machine as before and
//! refuses an asleep or gone one ([`ConnMacApp::passive_link_blocked`]).
//!
//! Active agents (slice 5C-5): when Hub's `Live` answer says the agent asks for input, awaits
//! approval or failed, the page closes and the thread opens in the editable Conn chat on
//! its own environment ([`ConnMacApp::open_remote_child`]), so the user can answer it. The main chat
//! goes by thread id alone, so a thread whose id also names a thread on another environment, or
//! a machine Orbit's cached fleet does not list awake, stays on the read-only page.

use conn_desktop::orbit::tasks::AgentState;
use conn_desktop::orbit::{
    AgentLinkDisposition, AgentLinkError, AgentLinkErrorKind, AgentLinkHistory,
    AgentLinkHistoryReason, AgentLinkHistoryState, AgentLinkRevocation, AgentLinkRevocationReason,
    AgentLinkTarget,
};
use gpui_kit::{AppContext as _, Context, Entity, Task, Window};

use super::ConnMacApp;
use super::thread_links::LinkEnvironment;
use crate::chat::ChatView;
use crate::panels::TaskAgentPresentationPhase;

/// The agent conversation the task panel shows.
pub(super) struct TaskAgentView {
    /// The Orbit target it runs on, or the primary environment's id.
    pub(super) environment: String,
    pub(super) thread: String,
    /// The thread as the task panel asked for it. With `task_id` it keys every write to the
    /// panel's [`crate::panels::TaskAgentPresentation`], even after Hub names the live thread.
    requested_thread: String,
    /// The task the task panel opened it from, when it named one.
    task_id: Option<i64>,
    /// The page's read-only chat.
    pub(super) chat: Entity<ChatView>,
    phase: TaskAgentPhase,
    /// The Hub lookup in flight. Owned here, never detached: closing or replacing the page drops
    /// it, which cancels the read.
    resolve: Option<Task<()>>,
    /// Tells this page's lookup from a replaced page's.
    generation: u64,
}

/// Where the agent page stands.
#[derive(Clone, Debug, PartialEq, Eq)]
enum TaskAgentPhase {
    /// Hub is being asked. The page holds, opens and shows nothing of the thread yet.
    Resolving,
    /// Open: the page holds its machine and draws the thread.
    Live,
    /// Hub kept only history for this link: the page says so and holds nothing.
    History(String),
    /// The page ended with an error (refused, unreachable, unknown, asleep). It holds nothing.
    Ended(String),
}

/// What the task panel's agent page shows, for the automation hook and tests.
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
    /// Hub's answer when the link opens history: why, and what history it kept.
    pub(crate) history: Option<String>,
    /// Whether Hub is still being asked.
    pub(crate) resolving: bool,
    /// The task the page was opened for.
    pub(crate) task_id: Option<i64>,
    /// The refusal the panel draws in place of the conversation (only a
    /// `Refused` presentation).
    pub(crate) overlay_error: Option<String>,
    /// Whether the panel draws the conversation (only a `ReadOnly` presentation).
    pub(crate) shows_conversation: bool,
}

impl ConnMacApp {
    /// Shows `thread_id` on `environment_id` (as a task's agent row names it) in the Tasks
    /// panel's agent page. With `task_id`, Hub decides first whether the conversation is live
    /// ([`crate::orbit_sync::resolve_agent_link`]); nothing is read, woken or contacted for it
    /// until Hub says so. Without one, an awake machine opens as before and an asleep or gone
    /// one is refused.
    pub(crate) fn open_task_agent(
        &mut self,
        environment_id: &str,
        thread_id: &str,
        task_id: Option<i64>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) {
        let environment = self.task_agent_environment_of(environment_id);
        // Replacing the page drops its lookup, which cancels it.
        let (chat, generation) = match self.task_agent.take() {
            Some(view) => (view.chat, view.generation.wrapping_add(1)),
            None => {
                let tokens = self.tokens.clone();
                let owner = cx.entity();
                let slots = self.regions.task_badges.clone();
                let chat = cx.new(|cx| {
                    let mut chat = ChatView::new(tokens, None, window, cx);
                    chat.set_read_only(true, cx);
                    chat.bind_badges(&owner, slots, cx);
                    chat
                });
                (chat, 0)
            }
        };
        // A new agent starts from an empty page, not the last one's rows.
        chat.update(cx, |chat, cx| {
            chat.set_thread(None, None, |_| crate::chat::SenderView::default(), cx);
            chat.set_connection(None, cx);
        });
        self.task_agent = Some(TaskAgentView {
            environment,
            thread: thread_id.to_owned(),
            requested_thread: thread_id.to_owned(),
            task_id,
            chat,
            phase: TaskAgentPhase::Resolving,
            resolve: None,
            generation,
        });
        // The panel already shows this request resolving (the panel wrote it when the page asked).
        // Whatever the last page held is let go while this one resolves.
        self.sync_linked_environments(cx);
        self.sync_open_threads(cx);

        let Some(task_id) = task_id else {
            // No task: never guessed from the thread id. An asleep or gone machine is refused.
            let blocked = self
                .task_agent
                .as_ref()
                .and_then(|view| self.passive_link_blocked(&view.environment));
            match blocked {
                Some(message) => self.end_task_agent(TaskAgentPhase::Ended(message), cx),
                None => self.open_live_task_agent(cx),
            }
            return;
        };
        let target = AgentLinkTarget::conversation(task_id, environment_id, thread_id);
        let lookup = crate::orbit_sync::resolve_agent_link(target);
        let task = cx.spawn(async move |this, cx| {
            let outcome = lookup.await;
            let _ = this.update(cx, |app, cx| {
                app.task_agent_resolved(generation, outcome, cx);
            });
        });
        if let Some(view) = self.task_agent.as_mut()
            && view.generation == generation
            && view.phase == TaskAgentPhase::Resolving
        {
            view.resolve = Some(task);
        }
        cx.notify();
    }

    /// The Orbit target id (or the primary's id) an agent row's environment id names.
    fn task_agent_environment_of(&self, environment_id: &str) -> String {
        match self.link_environment(environment_id) {
            LinkEnvironment::Target(target) => target,
            LinkEnvironment::Primary => self.primary_environment_id(),
            LinkEnvironment::Unknown => environment_id.to_owned(),
        }
    }

    /// Hub answered the lookup of page `generation`. A replaced or closed page's answer changes
    /// nothing.
    fn task_agent_resolved(
        &mut self,
        generation: u64,
        outcome: conn_desktop::orbit::AgentLinkResult,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(view) = self.task_agent.as_mut().filter(|view| {
            view.generation == generation && view.phase == TaskAgentPhase::Resolving
        }) else {
            return;
        };
        view.resolve = None;
        let task_id = view.task_id;
        match outcome {
            Ok(AgentLinkDisposition::Live(link)) => {
                // Hub vouched for this Conn Server and thread just now.
                let environment = self.task_agent_environment_of(&link.environment_id);
                if link.state.is_some_and(opens_in_conn_mac_chat)
                    && self.conn_mac_chat_can_open(&environment, &link.thread_id)
                {
                    self.open_task_agent_in_conn_mac_chat(&environment, &link.thread_id, cx);
                    return;
                }
                if let Some(view) = self.task_agent.as_mut() {
                    view.environment = environment.clone();
                    view.thread = link.thread_id;
                }
                // Orbit's fleet list here may lag Hub's fresh answer: read it again (a passive
                // read), so the planner pairs the machine. Never a wake.
                if self
                    .orbit
                    .fleet
                    .find_by_server_id(&environment)
                    .is_some_and(|target| !target.is_awake())
                {
                    self.refresh_orbit_fleet(cx);
                }
                self.open_live_task_agent(cx);
            }
            Ok(AgentLinkDisposition::History(history)) => {
                self.end_task_agent(TaskAgentPhase::History(history_message(&history)), cx);
            }
            Ok(AgentLinkDisposition::Revoked(revocation)) => {
                self.end_task_agent(TaskAgentPhase::Ended(revoked_message(&revocation)), cx);
            }
            Err(error) => {
                self.end_task_agent(TaskAgentPhase::Ended(error_message(&error, task_id)), cx);
            }
        }
    }

    /// Whether an active agent's thread (`thread_id` on `environment`, as Hub just confirmed it
    /// live) can open in the editable Conn chat. The main chat goes by thread id alone, so
    /// it opens only when that id names nothing on another environment; a machine Orbit's
    /// cached fleet still lists asleep or does not list is left to the read-only page as well,
    /// which re-reads the fleet and never wakes it.
    fn conn_mac_chat_can_open(&self, environment: &str, thread_id: &str) -> bool {
        let primary = self.primary_environment_id();
        if self.shell.find_thread(thread_id).is_some() {
            let owner = self
                .linked_environment_of_thread(thread_id)
                .unwrap_or(&primary);
            if owner != environment {
                return false;
            }
        }
        environment == primary
            || self.linked_connection(environment).is_some()
            || self
                .orbit
                .fleet
                .find_by_server_id(environment)
                .is_some_and(|target| target.is_awake())
    }

    /// Opens an active agent's thread in the editable Conn chat: the read-only page closes
    /// and the main chat selects the thread on its own environment, connecting that machine
    /// through Orbit when it is not yet (never waking it).
    fn open_task_agent_in_conn_mac_chat(
        &mut self,
        environment: &str,
        thread_id: &str,
        cx: &mut Context<'_, Self>,
    ) {
        self.close_task_agent(cx);
        self.open_remote_child(environment, thread_id, cx);
        cx.notify();
    }

    /// Opens the page's conversation: the panel draws its read-only chat, and its machine is held
    /// and connected (never woken).
    fn open_live_task_agent(&mut self, cx: &mut Context<'_, Self>) {
        let primary = self.primary_environment_id();
        let Some(view) = self.task_agent.as_mut() else {
            return;
        };
        view.phase = TaskAgentPhase::Live;
        let environment = view.environment.clone();
        let chat = view.chat.clone();
        self.present_task_agent(Some(TaskAgentPresentationPhase::ReadOnly(chat)), cx);
        if environment != primary && self.linked_connection(&environment).is_none() {
            self.link_child_environment(&environment, cx);
        } else {
            self.sync_linked_environments(cx);
        }
        self.sync_open_threads(cx);
        self.sync_task_agent_chat(cx);
        cx.notify();
    }

    /// Ends the page in `phase` (history or an error): it shows that in place of the
    /// conversation and holds, opens and shows nothing of the thread.
    fn end_task_agent(&mut self, phase: TaskAgentPhase, cx: &mut Context<'_, Self>) {
        let Some(view) = self.task_agent.as_mut() else {
            return;
        };
        view.resolve = None;
        view.phase = phase.clone();
        let chat = view.chat.clone();
        chat.update(cx, |chat, cx| {
            chat.set_thread(None, None, |_| crate::chat::SenderView::default(), cx);
            chat.set_connection(None, cx);
        });
        let shown = match phase {
            TaskAgentPhase::History(notice) => TaskAgentPresentationPhase::History(notice),
            TaskAgentPhase::Ended(message) => TaskAgentPresentationPhase::Refused(message),
            TaskAgentPhase::Resolving | TaskAgentPhase::Live => {
                TaskAgentPresentationPhase::Resolving
            }
        };
        self.present_task_agent(Some(shown), cx);
        self.sync_linked_environments(cx);
        self.sync_open_threads(cx);
        cx.notify();
    }

    /// Closes the task panel's agent page: its thread and, when nothing else needs it, its
    /// machine are let go.
    /// When the panel still shows it (an editable Conn chat took it over), the panel clears
    /// it in the same update, so it never stays resolving.
    pub(crate) fn close_task_agent(&mut self, cx: &mut Context<'_, Self>) {
        if self.task_agent.is_none() {
            return;
        }
        self.present_task_agent(None, cx);
        self.task_agent = None;
        self.sync_linked_environments(cx);
        self.sync_open_threads(cx);
    }

    /// Writes `phase` (or `None`) to what the panel shows for this page, keyed on the request
    /// the panel opened. The panel drops it when it closed the agent or opened another, so a late
    /// reply never brings a closed agent back.
    fn present_task_agent(
        &self,
        phase: Option<TaskAgentPresentationPhase>,
        cx: &mut Context<'_, Self>,
    ) {
        let Some(view) = self.task_agent.as_ref() else {
            return;
        };
        let (task_id, thread) = (view.task_id, view.requested_thread.clone());
        self.right_panel.update(cx, |panel, cx| {
            panel.set_task_agent_presentation(task_id, &thread, phase, cx);
        });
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
    /// linked environment's Orbit id, and the thread id. `None` when no page is open, it is not
    /// live, or its primary environment has no server.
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

    /// Ends the agent page with `message` when the Hub refused the session of the machine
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
        self.end_task_agent(TaskAgentPhase::Ended(message), cx);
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
        let shown = self
            .right_panel
            .read(cx)
            .task_agent_presentation()
            .filter(|shown| shown.is_request(view.task_id, &view.requested_thread));
        let overlay_error = shown.and_then(|shown| shown.refusal().map(str::to_owned));
        let shows_conversation = shown.is_some_and(|shown| shown.shows_conversation());
        Some(TaskAgentSnapshot {
            environment: view.environment.clone(),
            thread: view.thread.clone(),
            shown_thread: chat.shown_thread_id().map(str::to_owned),
            message_ids: chat.rendered_message_ids(),
            read_only: chat.is_read_only(),
            error: match &view.phase {
                TaskAgentPhase::Ended(message) => Some(message.clone()),
                _ => None,
            },
            history: match &view.phase {
                TaskAgentPhase::History(message) => Some(message.clone()),
                _ => None,
            },
            resolving: view.phase == TaskAgentPhase::Resolving,
            task_id: view.task_id,
            overlay_error,
            shows_conversation,
        })
    }

    /// Test helper: the Hub refuses the session of `environment_id` with `status`, as
    /// pairing the agent page's machine reports it.
    #[cfg(test)]
    pub(crate) fn refuse_task_agent_session_for_test(
        &mut self,
        environment_id: &str,
        status: u16,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        let error = conn_desktop::orbit::ProfileError::Hub {
            code: "node_access.required".to_owned(),
            message: "Access required.".to_owned(),
            status,
        };
        self.task_agent_session_refused(environment_id, &error, cx)
    }

    /// Test helper: the agent page's conversation.
    #[cfg(test)]
    pub(crate) fn task_agent_chat_for_test(&self) -> Option<Entity<ChatView>> {
        self.task_agent.as_ref().map(|view| view.chat.clone())
    }

    /// Test helper: the agent page's machine and thread.
    #[cfg(test)]
    pub(crate) fn task_agent_for_test(&self) -> Option<(String, String)> {
        self.task_agent
            .as_ref()
            .map(|view| (view.environment.clone(), view.thread.clone()))
    }
}

/// Whether Hub's state of an agent makes it one the user acts on now, so its thread opens in
/// the editable Conn chat rather than the read-only page: it asks for input, awaits
/// approval, or failed. A working, idle or finished agent stays on the read-only page.
fn opens_in_conn_mac_chat(state: AgentState) -> bool {
    state.needs_attention() || state == AgentState::Failed
}

/// The page's words for a refused session, when the refusal is final: the Hub denied this
/// device the machine (`401`/`403`) or the machine is gone (`404`). `None` for a failure a later
/// try may get past (unreachable, timed out, busy).
fn session_denial_message(error: &conn_desktop::orbit::ProfileError) -> Option<String> {
    let conn_desktop::orbit::ProfileError::Hub { code, status, .. } = error else {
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

/// The page's words for a link Hub keeps only history for: why it is not live, and what Hub kept.
/// The task's history viewer (`#id`) reads it; nothing here wakes or contacts the machine.
fn history_message(history: &AgentLinkHistory) -> String {
    let why = match history.reason {
        AgentLinkHistoryReason::NotStarted => "This task hasn’t started, so its agent isn’t live.",
        AgentLinkHistoryReason::Asleep => "This agent’s Instance is asleep.",
        AgentLinkHistoryReason::Gone => "This agent’s Instance is gone.",
        AgentLinkHistoryReason::NotReady => "This agent’s Instance isn’t ready.",
        AgentLinkHistoryReason::StaleEnvironment => {
            "This conversation ran on an Instance the task no longer uses."
        }
        AgentLinkHistoryReason::NoConversation => "This agent has no conversation to open.",
    };
    let task = history.task_id;
    let kept = match history.state {
        AgentLinkHistoryState::Available => {
            format!("Its history is kept: open #{task} to read it.")
        }
        AgentLinkHistoryState::Incomplete => match history.detail.as_deref() {
            Some(detail) if !detail.trim().is_empty() => format!(
                "Its kept history is incomplete ({detail}): open #{task} to read what was kept."
            ),
            _ => format!("Its kept history is incomplete: open #{task} to read what was kept."),
        },
        AgentLinkHistoryState::Unavailable => "No history was kept for it.".to_owned(),
        AgentLinkHistoryState::Archived => format!("Task #{task}’s history was archived."),
    };
    format!("{why} {kept}")
}

/// The page's words when Hub refused this device the task. Names no token or header.
fn revoked_message(revocation: &AgentLinkRevocation) -> String {
    match revocation.reason {
        AgentLinkRevocationReason::Unauthenticated => {
            "Orbit no longer recognizes this device. Sign in again to open this agent.".to_owned()
        }
        AgentLinkRevocationReason::NotANode => {
            "This device is no longer an Orbit Node, so it can’t open this agent.".to_owned()
        }
        AgentLinkRevocationReason::AccessRequired | AgentLinkRevocationReason::Forbidden => {
            format!(
                "You no longer have access to task #{}’s agents.",
                revocation.task_id
            )
        }
    }
}

/// The page's words when Hub could not say where the link stands. None of these means the
/// device lost access, and none falls back to a wake or the Conn Server.
fn error_message(error: &AgentLinkError, task_id: Option<i64>) -> String {
    let task = task_id.map_or_else(|| "this task".to_owned(), |id| format!("task #{id}"));
    match error.kind {
        AgentLinkErrorKind::Transport => {
            "Couldn’t reach Orbit to check this agent. Try again in a moment.".to_owned()
        }
        AgentLinkErrorKind::InvalidResponse => {
            "Orbit sent an answer this version can’t read, so the agent stays closed.".to_owned()
        }
        AgentLinkErrorKind::NotFound => {
            format!("Orbit doesn’t record this conversation for {task}.")
        }
        AgentLinkErrorKind::Unavailable => "Orbit Tasks is switched off.".to_owned(),
        AgentLinkErrorKind::InvalidTarget => {
            format!("This link doesn’t name an agent of {task}.")
        }
    }
}
