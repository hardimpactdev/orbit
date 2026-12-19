//! Thread links: the `orbit://thread/<environmentId>/<threadId>` link "Copy thread link" writes, the
//! titles thread link chips show, and what a click on a chip opens.
//!
//! The parser for every scheme (`orbit://thread/…` and the older `conn://thread/…` and
//! `t3-thread://v2/…`) is `conn_desktop::control::parse_thread_link`; the chip label rules are in
//! `chat::thread_links`.

use conn_desktop::orbit::agent_links::AgentLinkErrorReason;
use conn_desktop::orbit::{
    AgentLinkDisposition, AgentLinkError, AgentLinkHistory, AgentLinkTarget,
};
use gpui_kit::Context;

use super::ConnApp;
use super::task_agent::{error_message, history_availability, history_reason, revoked_message};
use crate::chat::thread_links::{ThreadDirectory, ThreadLink, fingerprint, format_thread_link};

/// A passive link open (a thread chip, a saved `orbit://thread/…` or `conn://thread/…` link)
/// that waits for Hub before it opens anything of an Orbit Instance.
#[derive(Clone, Debug)]
pub(super) enum PassiveOpen {
    /// [`ConnApp::open_thread_link`], with the environment named by its Orbit target id.
    Link(ThreadLink),
    /// [`ConnApp::activate_thread`] (a deep link or a control request).
    Activate {
        thread_id: String,
        environment_id: String,
    },
}

impl PassiveOpen {
    fn environment(&self) -> Option<&str> {
        match self {
            Self::Link(link) => link.environment_id.as_deref(),
            Self::Activate { environment_id, .. } => Some(environment_id),
        }
    }

    fn thread(&self) -> &str {
        match self {
            Self::Link(link) => &link.thread_id,
            Self::Activate { thread_id, .. } => thread_id,
        }
    }
}

/// What a thread link's environment id names on this machine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum LinkEnvironment {
    /// The primary server.
    Primary,
    /// A linked environment or Orbit target, by its Orbit target id.
    Target(String),
    /// Nothing here goes by that id.
    Unknown,
}

impl ConnApp {
    /// The ids the primary server goes by in a thread link: the environment id its config names
    /// (the one the Conn Server writes into its own links), and the id the app knows it by.
    fn primary_link_environments(&self) -> Vec<String> {
        let mut ids: Vec<String> = Vec::new();
        for id in [
            self.primary_environment.clone(),
            Some(self.primary_environment_id()),
        ]
        .into_iter()
        .flatten()
        {
            if !ids.contains(&id) {
                ids.push(id);
            }
        }
        ids
    }

    /// Every thread of the merged shell with the linked environment it lives on (`None` for the
    /// primary server's).
    fn link_directory_threads(&self) -> impl Iterator<Item = (&str, Option<&str>, &str)> {
        self.shell.threads.iter().map(|thread| {
            (
                thread.id.as_str(),
                self.linked_environment_of_thread(&thread.id),
                thread.title.as_str(),
            )
        })
    }

    /// The directory chips look titles up in: the primary server's threads and every linked
    /// environment's, from the merged shell.
    pub(super) fn thread_link_directory(&self) -> ThreadDirectory {
        ThreadDirectory::new(
            self.primary_link_environments(),
            self.link_directory_threads(),
        )
    }

    /// Hands the chat the thread titles its chips show, when they changed. Scans the list only
    /// when a thread came, went, took another title or moved environment since the last scan
    /// ([`Self::thread_directory_stale`]), not on every chat sync.
    pub(super) fn sync_thread_directory(&mut self, cx: &mut Context<'_, Self>) {
        let primary = self.primary_link_environments();
        if !self.thread_directory_stale(&primary) {
            return;
        }
        let print = fingerprint(&primary, self.link_directory_threads());
        self.chat.update(cx, |chat, cx| {
            chat.set_thread_directory(print, || self.thread_link_directory(), cx);
        });
    }

    /// The link "Copy thread link" writes for `thread_id`:
    /// `orbit://thread/<environmentId>/<threadId>`,
    /// with the environment the thread lives on, so the link opens it on any machine.
    ///
    /// A linked thread names its environment by the id its own server reports, as the links that
    /// server writes do. An Orbit target id can differ from it, so the target id stands in only
    /// until that environment's config has loaded.
    pub(crate) fn thread_link_for(&self, thread_id: &str) -> String {
        let environment = match self.linked_environment_of_thread(thread_id) {
            Some(linked) => self
                .linked_server_environment_id(linked)
                .unwrap_or(linked)
                .to_owned(),
            None => self
                .primary_environment
                .clone()
                .unwrap_or_else(|| self.primary_environment_id()),
        };
        format_thread_link(&environment, thread_id)
    }

    /// What the environment id of a thread link names on this machine. A link carries the id its
    /// server reports for itself (`ServerConfigState::environment_id`), while Orbit targets are
    /// looked up by their target id, so either one matches: a linked environment by its Orbit
    /// target id or by the id its server reports, and the primary server by any id it goes by.
    /// The primary comes first: it is usually an Orbit target too.
    pub(super) fn link_environment(&self, id: &str) -> LinkEnvironment {
        if self.primary_link_environments().iter().any(|own| own == id) {
            return LinkEnvironment::Primary;
        }
        let targets = self.linked_target_ids();
        if targets.iter().any(|target| target == id)
            || self.orbit.fleet.find_by_server_id(id).is_some()
        {
            return LinkEnvironment::Target(id.to_owned());
        }
        targets
            .into_iter()
            .find(|target| self.linked_server_environment_id(target) == Some(id))
            // A saved environment whose server is not connected since launch (an asleep
            // Instance) is found by the id its saved copy recorded.
            .or_else(|| self.saved_environment_by_server_id(id))
            .map_or(LinkEnvironment::Unknown, LinkEnvironment::Target)
    }

    /// Why a passive open (a link, a subagent click) must not reach `environment`: an Orbit
    /// Instance the fleet reports asleep, which only an explicit Wake may start. `None` when
    /// the open may go ahead as it always did (the primary, a connected or awake machine, or
    /// one Orbit does not list, which each opener reports itself).
    pub(super) fn passive_open_block(&self, environment: &str) -> Option<String> {
        if environment == self.primary_environment_id()
            || self.linked_connection(environment).is_some()
        {
            return None;
        }
        let target = self.orbit.fleet.find_by_server_id(environment)?;
        (target.is_instance() && !target.is_awake()).then(|| {
            format!(
                "{} is asleep. Wake it from Mission Control to open this thread; opening a link never wakes it.",
                target.display_title()
            )
        })
    }

    /// Whether a passive open on `environment` asks Hub first: an Orbit Instance this app has
    /// no live connection to, so the open could wake it or reach a Station that is gone.
    pub(super) fn passive_open_needs_hub(&self, environment: &str) -> bool {
        environment != self.primary_environment_id()
            && self.linked_connection(environment).is_none()
            && self
                .orbit
                .fleet
                .find_by_server_id(environment)
                .is_some_and(conn_desktop::orbit::OrbitServerTarget::is_instance)
    }

    /// Asks Hub about `open` before anything of its Instance opens
    /// ([`crate::orbit_sync::resolve_agent_link`]). A bare link carries no task: Hub's own fleet
    /// and task records name it, never the thread id alone.
    pub(super) fn resolve_passive_open(&mut self, open: PassiveOpen, cx: &mut Context<'_, Self>) {
        let Some(environment) = open.environment().map(str::to_owned) else {
            return;
        };
        self.linked.passive_open_gen += 1;
        let generation = self.linked.passive_open_gen;
        self.chat.update(cx, |chat, cx| {
            chat.set_error(None, cx);
            chat.set_notice(Some("Checking this thread with Orbit…".to_owned()), cx);
        });
        let target = AgentLinkTarget::thread(environment, open.thread());
        let task = crate::live::RT.spawn(crate::orbit_sync::resolve_agent_link(target));
        cx.spawn(async move |this, cx| {
            let outcome = task.await.unwrap_or_else(|_| {
                Err(AgentLinkError {
                    reason: AgentLinkErrorReason::Unreachable,
                    message: "The Orbit Gateway did not answer.".to_owned(),
                })
            });
            let _ = this.update(cx, |app, cx| {
                app.apply_passive_open(generation, open, outcome, cx);
            });
        })
        .detach();
    }

    /// Acts on Hub's answer for a passive open: a live conversation, or an ordinary thread on
    /// an awake machine, opens as before; history shows in the Tasks panel; anything else
    /// fails closed with words in the chat. None of them wakes the Instance.
    pub(super) fn apply_passive_open(
        &mut self,
        generation: u64,
        open: PassiveOpen,
        outcome: Result<AgentLinkDisposition, AgentLinkError>,
        cx: &mut Context<'_, Self>,
    ) {
        if self.linked.passive_open_gen != generation {
            return;
        }
        self.chat.update(cx, |chat, cx| chat.set_notice(None, cx));
        let environment = open.environment().unwrap_or_default().to_owned();
        let blocked = match outcome {
            Ok(AgentLinkDisposition::Live(_)) => None,
            Ok(AgentLinkDisposition::NotTaskAgent(_)) => self.passive_open_block(&environment),
            Ok(AgentLinkDisposition::History(history)) => {
                self.show_link_history(&history, cx);
                return;
            }
            Ok(AgentLinkDisposition::Revoked(revoked)) => Some(revoked_message(&revoked)),
            Err(error) => Some(error_message(None, &error)),
        };
        if let Some(message) = blocked {
            self.chat
                .update(cx, |chat, cx| chat.set_error(Some(message), cx));
            cx.notify();
            return;
        }
        match open {
            PassiveOpen::Link(link) => {
                self.open_thread_link_checked(&link, cx);
            }
            PassiveOpen::Activate {
                thread_id,
                environment_id,
            } => {
                self.activate_thread_checked(&thread_id, Some(&environment_id), cx);
            }
        }
    }

    /// A link to a task agent's conversation that is no longer live: the Tasks panel shows the
    /// task, whose history keeps it, and the chat says why. Nothing wakes or asks its machine.
    fn show_link_history(&mut self, history: &AgentLinkHistory, cx: &mut Context<'_, Self>) {
        let message = format!(
            "{} {} It’s shown in task #{}.",
            history_reason(history.reason),
            history_availability(history.state),
            history.task_id
        );
        self.chat
            .update(cx, |chat, cx| chat.set_notice(Some(message), cx));
        self.select_right_panel_tab(conn_state::RightPanelTab::Tasks, cx);
        let task_id = history.task_id;
        self.right_panel
            .update(cx, |panel, cx| panel.open_task(task_id, cx));
        cx.notify();
    }

    /// Opens the thread a link names, as a click on its chip does. A thread of the merged shell
    /// opens where it lives; one of another Orbit server connects to that server first (the
    /// thread opens once it is up). An Orbit Instance with no live connection is asked about
    /// through Hub first and never woken ([`Self::apply_passive_open`]). `false` when nothing
    /// matches.
    pub(crate) fn open_thread_link(
        &mut self,
        link: &ThreadLink,
        cx: &mut Context<'_, Self>,
    ) -> bool {
        // Name the environment by its Orbit target id, whichever id the link carries.
        let link = &ThreadLink {
            environment_id: link.environment_id.as_ref().map(|id| {
                match self.link_environment(id) {
                    LinkEnvironment::Target(target) => target,
                    LinkEnvironment::Primary | LinkEnvironment::Unknown => id.clone(),
                }
            }),
            thread_id: link.thread_id.clone(),
        };
        // An Instance this app has no live connection to: Hub first, before its saved copy,
        // a wake or its Station.
        if link
            .environment_id
            .as_deref()
            .is_some_and(|environment| self.passive_open_needs_hub(environment))
        {
            self.resolve_passive_open(PassiveOpen::Link(link.clone()), cx);
            return true;
        }
        self.open_thread_link_checked(link, cx)
    }

    /// [`Self::open_thread_link`] once nothing waits for Hub: `link` names its environment by
    /// its Orbit target id.
    fn open_thread_link_checked(&mut self, link: &ThreadLink, cx: &mut Context<'_, Self>) -> bool {
        if let Some(found) = self.thread_link_directory().resolve(link) {
            // The merged shell holds linked environments' threads too: selecting is enough.
            self.pending_open_thread = None;
            self.select_thread(found.thread_id, cx);
            return true;
        }
        if let Some(environment) = link.environment_id.as_deref()
            && self.linked_connection(environment).is_some()
        {
            self.open_remote_child(environment, &link.thread_id, cx);
            return true;
        }
        self.activate_thread_checked(&link.thread_id, link.environment_id.as_deref(), cx)
    }

    /// Opens a Conn link clicked in a message, or chosen from its menu: a link that names a
    /// thread opens as a click on its chip does ([`Self::open_thread_link`]), any other as the
    /// system's URL handler would hand it over ([`Self::handle_deep_link`]).
    pub(crate) fn open_chat_deep_link(&mut self, url: &str, cx: &mut Context<'_, Self>) -> bool {
        match conn_desktop::control::parse_deep_link(url) {
            Some(conn_desktop::control::DeepLink::Thread {
                thread_id,
                environment_id,
            }) => self.open_thread_link(
                &ThreadLink {
                    environment_id,
                    thread_id,
                },
                cx,
            ),
            Some(_) => self.handle_deep_link(url, cx),
            None => false,
        }
    }
}
